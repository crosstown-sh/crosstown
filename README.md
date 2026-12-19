# crosstown

`xt` runs builds and tests on this machine, your own SSH servers, rented machines, GitHub Actions or CircleCI. It streams the output back and exits with the command's exit code.

```
$ xt run -- cargo nextest run -p server
xt: run 261201-183327-ebbe on box slot 2 (a9f84c07cb with changes)
...
xt: run 261201-183327-ebbe exited 0 after 4m12s
```

Many agents or people can call it at once. Each request waits its turn. It goes to a target that has run this project before and still has its build output, then to free capacity, then to paid capacity if you allow it.

[Preview the landing page, quickstart and searchable guides](site/README.md) locally.

## Install

On a Mac, install the app with Homebrew. On Linux, or on a Mac without Homebrew, run the install script. It needs no sudo.

~~~sh
brew install --cask crosstown-sh/tap/crosstown
curl -fsSL https://crosstown.sh/install | sh
~~~

Both install the tray menu, the local dashboard, `xt` and `xtd` from the signed [GitHub release](https://github.com/crosstown-sh/crosstown/releases/latest). The script checks the download against the release's signed `SHA256SUMS` with the system's `ssh-keygen` or OpenSSL 3 before it installs anything. It makes a [managed installation](docs/updates.md#update-the-whole-desktop-app) in `~/.local/share/crosstown`, links `~/.local/bin/xt` and prints the next command, usually `xt ui --connections`. It leaves shell profiles and other installations alone. Homebrew links `xt` into its own `bin` directory. [docs/releasing.md](docs/releasing.md) describes how releases are built and signed.

### Mac app

The [Crosstown app](docs/tray.md#install-the-mac-app) includes the menu bar, local dashboard, `xt` and `xtd`. Each release has a Developer ID signed and notarised ZIP for Apple silicon ([`Crosstown-macOS-arm64.zip`](https://github.com/crosstown-sh/crosstown/releases/latest/download/Crosstown-macOS-arm64.zip)) and Intel ([`Crosstown-macOS-x64.zip`](https://github.com/crosstown-sh/crosstown/releases/latest/download/Crosstown-macOS-x64.zip)).

To install by hand, check the ZIP against the release's `SHA256SUMS`, unzip it, move **Crosstown.app** into **Applications** and open it. Choose **Connections** from the traffic light menu and add this machine if the workspace is empty. Choose **Copy Terminal setup for xt** and paste it into a fresh terminal. With the app in Applications, the setup and first check look like this.

~~~sh
export PATH="/Applications/Crosstown.app/Contents/MacOS:$PATH"
xt targets
~~~

### Linux app

The [portable Linux app](docs/tray.md#install-the-linux-app) includes the tray menu, dashboard, `xt` and `xtd` for ARM64 ([`Crosstown-linux-arm64.tar.gz`](https://github.com/crosstown-sh/crosstown/releases/latest/download/Crosstown-linux-arm64.tar.gz)) or x86-64 ([`Crosstown-linux-x64.tar.gz`](https://github.com/crosstown-sh/crosstown/releases/latest/download/Crosstown-linux-x64.tar.gz)). To install by hand, check the archive against the release's signed `SHA256SUMS` and extract it in a new private directory. In the extracted `Crosstown` folder check `sha256sum -c SHA256SUMS`. If it passes, run `export PATH="$PWD/bin:$PATH"` in a fresh terminal and start `xt-tray` or `xt ui`. A local command needs Bash. Use Git for project builds.

The [Windows x64 client](docs/tray.md#windows-workspace-client) connects to an existing console on loopback. It can display runs and open the workspace. Windows cannot host jobs.

Once the Mac or Linux desktop app is in a permanent location, **Terminal link → Link xt in ~/.local/bin** makes `xt` available to shells with that directory on PATH. [Check or remove the link](docs/tray.md#terminal-link) before changing installations.

### Remove Crosstown

Let running jobs finish. For an install from the script, run it again with `--uninstall`. It stops the queue it started, removes its [login service](#running-the-local-queue-at-login) and terminal link, switches off its shims and deletes `~/.local/share/crosstown`. It leaves alone anything another installation made.

~~~sh
curl -fsSL https://crosstown.sh/install | sh -s -- --uninstall
~~~

For Homebrew or a manual install, turn off what you set up from the app first: **Terminal link → Remove this xt link** (or `xt-tray --unlink-xt`), `xt setup xtd --uninstall` for the login service and `xt shims off` for shims. Quit Crosstown, then run `brew uninstall --cask crosstown` or delete the app or extracted folder. Either way, remove the shim directory from PATH in your shell profile if you added it there.

Settings and history stay until you delete them as a separate step. `--uninstall --purge` for the script, or `brew uninstall --zap --cask crosstown` for Homebrew, deletes `~/.config/crosstown` and `~/.local/state/crosstown`, including targets, run logs and shims. Device keys and sign-ins stay in the keychain or secret service under `crosstown.identity.v1` and `crosstown`.

### Developer builds

For a managed command-line installation, see [signed updates](docs/updates.md). A separate installation can follow your own release channel. Automatic checks are opt-in.

~~~sh
cargo build --locked --release --bins
export PATH="$PWD/target/release:$PATH"
~~~

For an isolated local trial, leave both executables in the build directory. Run this from the crosstown checkout. The trial uses its own build, configuration and state directory. This example runs a single command and reads machine capacity.

```sh
(
  cargo build --locked --release --target-dir target/standalone-check --bins || exit 1
  trial=$(mktemp -d) || exit 1
  export XT_CONFIG="$trial/targets.toml" XT_STATE_DIR="$trial/state"
  "$PWD/target/standalone-check/release/xt" add here --local --slots 3 || exit 1
  "$PWD/target/standalone-check/release/xt" targets --probe here
  "$PWD/target/standalone-check/release/xt" run -t here -- 'echo "slot $XT_SLOT"'
)
```

For paired devices on a private network, a [direct worker](docs/direct-worker.md) can accept signed jobs over pinned TLS. On a private IPv4 subnet, [find a paired worker](docs/direct-worker.md#find-a-worker-on-the-lan) with `xtd peer --discover` on the worker and `--direct discover` on the client. If the worker cannot accept inbound connections, both ends can dial a [private relay](docs/direct-worker.md#use-a-private-relay). On changing networks, [list fallback addresses](docs/direct-worker.md#try-direct-addresses-before-a-relay) for one target with `xt add --direct IP:PORT --fallback relay://IP:PORT`. Use `xt targets` to compare [direct and relay traffic](docs/direct-worker.md#read-worker-traffic) on this client. Use a dedicated account for mutually trusted callers. Each allowed key can run shell commands as that account.

The Mac and Linux packages include Linux ARM64 and x86-64 SSH workers. For SSH, the client uses the adjacent `xtd` on the same OS and CPU or selects a matching helper from the app bundle or a [signed release with extra workers](docs/updates.md#include-ssh-workers-for-other-platforms). An explicit `xtd_path` on a target overrides that choice. It names a local executable built for that host. Check all SSH targets with `xt doctor --ssh` without installing helpers or checking other providers. For an offline check of declared platforms use `xt doctor --ssh --offline --json`. The host needs Bash, Git, tar and either `sha256sum` or `shasum`. Before routing builds or tests, run `xt targets --probe NAME` against each SSH worker. It can install the versioned helper and must return a capacity reading. A client on macOS needs a Linux build of `xtd` to probe a Linux worker even when both use ARM64. If a matching executable is unavailable, the compatibility script for simple commands also needs `setsid` or Perl. It lacks the native supervisor's slot lock, capacity probe and resource measurements.

## Adding machines and provider targets

Open **Connections** in the tray or run `xt ui --connections` to [browse the library](docs/connections.md). Pick a service, review the generated target and save it. To inspect the same presets in a terminal, run `xt connections` or `xt connections --search CI --json`. For example, `xt connect tesser --name checks --set repo=team/xt-runs --dry-run` previews a GitHub Actions target. New connections default to one slot and explicit selection. [Choose the slot count and placement](docs/connections.md#choose-slots-and-placement) in the form or use `--set slots=3 --set placement=automatic` for a trusted destination. Use `xt discover tesser --auth github-cli` to list accessible private repositories and `xt check-connection checks` to verify the saved destination. For another project on the same account, [reuse the provider](docs/connections.md#reuse-a-provider) with `xt reuse-connection checks batch --set repo=team/other`. Review changes with `xt edit-connection checks --set branch=release/jobs` or `xt disconnect checks`. Both require `--apply` to save.

`xt targets` counts a slot on an owned worker as free only when the worker has confirmed it in the past 30 seconds and the local slot is clear. After a failed check, `xt targets --json` includes `probe_failure` with the reason and time. The [workspace and tray](docs/console.md#inspect-a-target) use the same report.

For a first local target, use `xt add here --local --slots 3`. This enables automatic placement on this machine. Use one local target per machine to avoid counting its slots twice.

~~~sh
xt add studio --direct 192.168.1.23:45000 --worker-device WORKER_PUBLIC_KEY --work-dir /srv/xt --slots 2 --dry-run
xt add worker --ssh builder@box --work-dir /srv/xt --tag render --tag sdk=16.10 --dry-run
xt import
xt import mini workstation --work-dir /srv/xt --slots 2 --dry-run --json
xt import --tailnet
xt import --tailnet buildbox --work-dir /srv/xt --dry-run
xt discover tailscale --all
xt discover tailscale --all --add buildbox studio --apply
~~~

`xt discover tailscale --all` finds the online Linux and macOS machines on your tailnet, checks each one with your SSH login and suggests a name, slots and tags. `--add` shows one review for the machines you name, and `--apply` saves them. See [Find machines on your tailnet](docs/connections.md#find-machines-on-your-tailnet).

`xt import` lists literal aliases in `~/.ssh/config`. Use `--ssh-config FILE` to read a different file. Discovery skips patterns and lines with quotes, escapes or negation. It never runs SSH directives or follows includes. Imported targets use the alias at connection time, so the SSH client still needs to resolve it with its usual configuration. `--tailnet` reads the local output of `tailscale status --json`. Select peers by the short names listed. Crosstown saves the full MagicDNS names and refuses ambiguous matches.

Review the host, tags and checkout directory, then repeat the command without `--dry-run`. Choose a dedicated absolute directory writable by the SSH user. Adding a host makes no connection and installs no helper. SSH targets default to explicit selection. Use `--auto` only when automatic placement is appropriate. Check `xt targets --json` before trying a remote run.

For any configured connector, `xt add batch --from batch.toml --dry-run --json` reads a trusted file containing a single target body. For example, take the fields below `[targets.batch]` in the [executor example](docs/external-executors.md#example), omitting the header. For a new provider, use `xt add batch --from batch.toml --provider-from studio.toml --dry-run`. Give the target a `provider` name. In the provider body use `[executor]` or `[machine]` for nested settings. The provider and first target are saved together. Omit `--provider-from` to use a provider already defined in `targets.toml`. The same method works for [machine providers](docs/external-machines.md) and built-in connectors. `--tag` adds labels, `--slots` overrides capacity and `--auto` enables automatic placement. Omitted `auto` in a file defaults to false. Review files before use because a target can specify programs and environment settings.

Both commands require member access. They validate the combined config and add all selected targets in one write. Existing names and groups are protected. A successful write preserves the previous text and replaces the file with a private copy using mode 0600. Symlinks, hard links and read-only files are refused. For a managed config, work on a separate copy using `XT_CONFIG`. Avoid manual edits during a write.

## Configure

`~/.config/crosstown/targets.toml`, or the file `$XT_CONFIG` names:

```toml
[defaults]
paid = "never"                  # or "ask", "always", "after 10m"

[targets.laptop]
kind = "local"                  # runs in place, at most 2 at once
slots = 2

[targets.box]
kind = "ssh"
host = "builder@203.0.113.10"
identity = "~/.ssh/builder_ed25519"
work_dir = "/srv/xt"
slots = 3
arch = "arm64"
env = { CARGO_TARGET_DIR = "{slot_dir}/target", PATH = "$HOME/.cargo/bin:$PATH" }
pass_env = ["DATABASE_URL", "APP_*"]

[providers.builds.github_app]
client_id = "Iv1.example"       # see Setting up GitHub

[targets.gh]
kind = "github"
provider = "builds"
auto = false
repo = "you/project"            # private project with the App installed
runs_on = "ubuntu-latest"
included_minutes = 2000
cache = "actions"
cache_key_files = ["Cargo.lock"]
env = { CARGO_TARGET_DIR = "{cache_dir}/target" }

[groups]
remote = ["box", "gh"]
```

`included_minutes` is the free allowance a month, in the provider's own units. `minute_rate` (default 1) is how many of those units one minute of this runner uses, not a price. Blacksmith counts 3,000 x64 2-vCPU minutes, and one minute of its 16-vCPU ARM runner uses 5 of them, so that target has `included_minutes = 3000` and `minute_rate = 5`. Once a provider's allowance is used, its targets count as paid.

A run on a provider can't bill more than its job's limit: its `--timeout` plus 10 minutes for the job's own steps, or without one the longest the provider lets a job run. That's the target's `max_job_minutes`: by default 360 on GitHub, and 60 on CircleCI, whose Free plan stops a job after an hour (set 180 for Performance, 300 for Scale). A run whose timeout wouldn't fit is refused (exit 125). GitHub gets the limit as the job's timeout. On CircleCI the step stops the setup and the command at the timeout, and may go that long without output (CircleCI's own default stops a step after 10 quiet minutes, which a long link outlasts). While a run is in flight, that whole limit at the runner's rate is held back from the provider's allowance, so runs started side by side can't spend past it. A run that may not pay (`--paid never`) goes only where its limit fits in what's left. It waits while runs in flight hold the minutes back, and is refused at once (exit 125) when this month's ledger alone leaves too little. Give such runs a realistic `--timeout`: without one, each holds back its target's longest job.

`xt left <target> [--timeout D]` says whether such a run fits now: exit 0 if it does, 1 if only once runs in flight end, while the target is held, or while it has no free slot (a run asked for now would wait behind the ones in flight), 2 if not this month. A caller that hands out slots asks it first. Given several targets (`xt left bs bs4 --timeout 45m --timeout 2h`), it asks for a run on each, one after another, as when one runner builds and another tests: the targets of one provider must fit together. One `--timeout` is every run's; several are each run's, in order.

A CircleCI target looks like this:

```toml
[targets.cci]
kind = "circleci"
project = "circleci/<org-id>/<project-id>"
definition_id = "<pipeline definition id>"
repo = "you/xt-runs"            # where its snapshots are pushed
executor = "machine"            # or "docker" (the default)
resource_class = "arm.large"
image = "ubuntu-2404:current"
cache = "restore"
```

[GitHub App targets](docs/github-app.md) exchange a signed request for a short-lived credential scoped to one project. For existing token-based targets, configure a command that prints the token or use an environment variable.

```toml
[targets.gh]
token_command = "gh auth token"          # the token gh already holds

[targets.cci]
token_command = "security find-generic-password -s crosstown -a circleci -w"
push_token_command = "gh auth token"     # pushes its snapshot to the runs repository
```

To share one credential across targets, configure [provider sign-in](docs/provider-login.md). `xt login NAME` opens a browser for a configured public OAuth client. For an imported token, use `xt login NAME --token-stdin` with a trusted pipe. External machine and job adapters receive the credential in one declared environment variable. A provider profile takes precedence over ambient variables.

Without a profile or command, a token-based GitHub target reads `GITHUB_TOKEN`, and a CircleCI target reads `CIRCLECI_TOKEN` for its API and `GITHUB_TOKEN` to push (`token_env` and `push_token_env` name others). `xt doctor` checks every target and says where each token came from and its length, never its value.

For token-based targets the provider token normally goes only to the API's own origin. A CircleCI target also sends it to `https://output.circle-artifacts.com`, where CircleCI serves a job's log, exit code and files, and which refuses a request without it. `artifacts_url` names another artifact host, for example a CircleCI server's. If a private download requires the same token on another host, explicitly trust that exact HTTPS host on the target, for example `credential_hosts = ["downloads.studio.example"]`. This grants access to the token. Subdomains and other ports are excluded. Once a redirect leaves the trusted hosts, later redirects cannot regain the token.

`xt` checks the privacy of the GitHub repository named by `push_url` and any separate GitHub workflow repository. It refuses Git remote names and URL rewrites that could redirect a push. For a different Git host, verify the repository is private and set `assume_private` to the exact same string as `push_url`, for example `"buildbox:team/runs.git"` for both. Use your own Git authentication for that host. The old `assume_private = true` setting is no longer accepted.

`xt login circleci` signs you in to CircleCI in the browser and keeps the token in the macOS Keychain (libsecret on Linux), so nobody copies one. CircleCI's tokens from this sign-in last 90 days; run it again to renew. `--store <command>` hands the token to your own command on stdin instead.

## Run

```
xt run [-t auto|<target>|<group>] [--ref <rev> | --files <path>... | --no-source] [--dirty[=tracked]] [--need <tag>]
       [--min-memory-gb <n>] [--fetch <path>]... [--out <dir>] [--env <NAME>]...
       [--junit <glob>]... [--fail-on-test-failures] [--artifact <name>=<glob>]...
       [--secret <name>]... [--shard <n>] [--timeout 30m] -- <command>
```

One argument after `--` is a shell line (`xt run -- 'make && make test'`). Several are run as that argv.

By default, local commands run in your directory. [Select files](#running-with-selected-files) to work on a copy or run outside a repository. Use [`--no-source`](#running-without-source-transfer) to run against files already on the machine. Otherwise SSH receives a snapshot of the Git working tree or the [Jujutsu working-copy commit](#using-jujutsu), including pending edits. GitHub and CircleCI targets take committed work only, unless you pass `--dirty`. Even then they refuse untracked files that look like secrets, such as `.env` and `*.pem`. `--dirty=tracked` sends changes to tracked files only, and refuses a tree that has untracked files, so the runner never tests a tree other than yours.

`xt run` exits with the command's code. Its own codes are 124 for a timeout, 125 when it couldn't run the command, and 130 when it was cancelled. Its own messages go to stderr, each line starting `xt:`.

If a CircleCI job ends but `xt` can't fetch its log and exit code, `xt` says "results unreachable" and exits 125. The run is recorded as `unreachable`, not `failed`: the command may well have passed. The job's page on CircleCI still has its log.

Other commands:

| command | |
|---|---|
| `xt rules [--json]` | read execution rules and the calling agent’s grant and usage |
| `xt mcp [--require-agent]` | serve agent tools over stdin and stdout |
| `xt results RUN [--json]` | see test failures, artifact names and shard IDs |
| `xt artifact RUN NAME [--out DIR]` | verify a named output or copy it to a new directory |
| `xt record RUN` | export the original signed run record |
| `xt verify FILE [--key PUBLIC_KEY]` | check the signature and signer |
| `xt ps [--all] [--json]` | runs queued and running |
| `xt warm TARGET [--once]` | supervise an opt-in [warm pool](docs/warm-pools.md) in the foreground. Idle time uses included minutes |
| `xt lease -t <target> [--foreground] [--no-source]` | reserve a slot and print its ID. With `--foreground` the reservation depends on the client staying alive |
| `xt watch -t <target> -- <command>` | run now and repeat on the same lease after working tree edits |
| `xt leases [--all] [--json]` | reserved slots and their current run IDs |
| `xt sessions [--all] [--json]` | local, SSH and paired worker terminals and their lease IDs |
| `xt setup ssh --print` | preview [OpenSSH access to paired workers](docs/direct-worker.md#connect-with-openssh) |
| `xt proxy TARGET.xt` | carry the SSH byte stream for OpenSSH’s ProxyCommand |
| `xt sessions -t WORKER [--json]` | live terminals accessible on that direct worker |
| `xt attach -t WORKER LEASE_ID` | resume directly on the worker from an authorised device |
| `xt ui [--demo] [--port N]` | inspect activity in a read-only dashboard |
| `xt ui --probes` | [check capacity and software](docs/console.md#check-a-target) on owned machines |
| `xt ui [--approvals] [--controls] [--submit]` | opt in to spending decisions, controls or command execution from the console |
| `xt classify cargo test --workspace` | show the command class and matching rule without running it |
| `xt logs --placement <run>` | explain the most recent queue decision as JSON |
| `xt daemon [status\|start\|stop] [--json]` | inspect, start or stop the local admission service |
| `xt setup shims` | create tool links and print the PATH setting |
| `xt update` | [install, check or apply a signed release](docs/updates.md) for the tools or [complete desktop app](docs/updates.md#update-the-whole-desktop-app) |
| `xt ui --login-queue` | [review or change the local login service](docs/console.md#start-the-queue-at-login) in a separate private browser session |
| `xt setup xtd --print` | preview the [local login service](#running-the-local-queue-at-login) |
| `xt setup xtd` | install and verify the current user’s local queue service |
| `xt setup xtd --uninstall` | remove that service once it is idle |
| `xt shims [on\|off\|status] [--json]` | inspect PATH order or switch interception for shells using this state directory |
| `xt shims capture on\|off [--apply] [--json]` | review or save the output policy for future intercepted commands |
| `xt overflow [-t WORKER ...] [--after WAIT] [--apply]` | select trusted overflow workers, or clear the list with `--off --apply` |
| `xt targets --probe <target>` | read a local or SSH machine's capacity, slot locks and software as JSON |
| `xt logs <run> [-f] [-n 100]` | [read or follow a run's log](#debugging-with-saved-output) |
| `xt logs --recent 3 --failed -n 40` | read the last 40 lines of each of the three latest failed runs |
| `xt logs --recent 10 --search failed -i -C 2 --limit 5 --json` | find failures across recent visible runs |
| `xt agent new <name> [--targets <targets>] [--budget 5usd] [--period monthly]` | issue a signed agent key on the admin device |
| `xt agent ls [--json]` | inspect grants, run counts and spending |
| `xt agent revoke <name>` | revoke an agent in the signed roster |
| `xt approve <run> [--deny]` | decide one pending spending request |
| `xt cancel <run>` | stop a run, queued or running, wherever it is |
| `xt reconcile [id]` | check orphaned leases and pending provider charges, optionally by run or lease ID |
| `xt sweep <target>` | reconcile a provider and report remaining scratch branches, jobs or unclaimed machines |
| `xt hold <target>` / `xt release <target>` | stop new runs starting on a target for a while |
| `xt add <name> --local` / `xt add <name> --ssh <host> --work-dir <dir>` | add a machine, optionally with `--tag`, `--slots` and `--dry-run` |
| `xt import [--tailnet]` | list candidates, then supply exact names and `--work-dir` to add them |
| `xt discover tailscale --all [--add NAME...] [--apply]` | [find, check and add machines on your tailnet](docs/connections.md#find-machines-on-your-tailnet); `xt discover ssh --all` does the same for `~/.ssh/config` |
| `xt device status --json` | check [signed device membership](docs/device-trust.md) |
| `xtd peer --listen IP:0 [--target NAME]` | accept signed roster exchanges and optionally share one local target’s capacity |
| `xtd peer --listen IP:PORT --worker-dir DIR --allow-key KEY` | [serve an owned worker](docs/direct-worker.md) for explicitly allowed public keys |
| `xtd relay --listen IP:PORT --worker-device KEY --allow-from IP` | [match outbound connections](docs/direct-worker.md#use-a-private-relay) for one paired worker |
| `xtd peer --relay IP:PORT --worker-dir DIR --allow-key KEY` | serve through a private relay, optionally alongside `--listen IP:PORT` |
| `xt peer KEY --address IP:PORT [--target NAME]` | [sync with a paired device](docs/device-trust.md#check-a-paired-device) and optionally sample capacity |
| `xt targets` | each target's slots and what last ran in them |
| `xt targets --json` | versioned capabilities, slot availability and recent readings without contacting remote hosts |
| `xt usage` | minutes used this month, and what's running where; with `billing = "user:NAME"` or `"org:NAME"` on a GitHub target, also what GitHub's bill says (the token needs read access to billing) |
| `xt usage --refresh TARGET [--json]` | fetch one configured billing account without managing instances, even while the target is held |
| `xt usage --json [--month YYYY-MM]` | read the local ledger, reservations and any [cached provider allowance](#reconciling-a-provider-allowance) for the current month |
| `xt doctor` | check the config, credentials and targets |
| `xt login NAME [--token-stdin \| --status \| --forget] [--json]` | manage a [configured provider credential](docs/provider-login.md) |
| `xt login circleci` | sign in to CircleCI in the browser and keep the token in the keychain |
| `xt setup github` | print the workflow, or [check a project App](docs/github-app.md) with `--target NAME` |
| `xt setup circleci` | print the CircleCI config a runs repository needs |

## Debugging with saved output

Use the run ID from stderr or `xt ps --all --json`. A unique prefix works too. In the browser, filter the run list and choose **Search logs** to see the first match in each saved log. Select a match to open its context. In the [output pane](docs/console.md#watch-output), choose **Find** to search recent text. Enter a phrase and select **Full log** to search from the start. The byte number above each match works with `xt logs RUN --from OFFSET`. **Jump to latest** returns to live output.

~~~sh
xt logs RUN -n 80 -f
xt logs RUN --search 'assertion failed' -i -C 3 --limit 5 --json
xt logs --recent 3 --failed -n 40
xt logs --recent 10 --search 'timed out' -i -C 1 --limit 4
xt logs --recent 20 --target studio --workspace orchard --search failed -i --first-per-run
xt logs RUN --from 4096 -f
~~~

`-n` or `--tail` counts lines from the end before searching. `-n 0 -f` waits for new output only. Plain single-run reads and tails preserve bytes, including an unfinished line. `--search` (also `--grep`) looks for a literal substring of up to 4,096 bytes. `-i` ignores ASCII case. `-C` includes up to 100 lines on each side and merges overlapping sections. Text search prints the byte offset followed by `:` for a match or `-` for context. `--recent N` selects up to 1,000 visible runs, newest first. Supply `--search`, `--tail` or both. A tail applies to each log. Each text line starts with the run ID. Runs without saved output count toward N and produce no lines. Follow mode needs one run. The limit counts lines or search hits across all selected runs, excluding context. A successful search with no hits prints nothing.

With `--recent`, add `--failed` to include nonzero command exits, failures, timeouts, refusals and unavailable workers. The dashboard’s **Failed** filter uses the same rule. Cancelled, superseded and preempted jobs stay out of this list. Add `--target NAME` or `--workspace NAME` to narrow the selection. Both names are exact matches against run history. Crosstown filters before counting the newest N runs. Use `--first-per-run` to see the first matching line from each distinct log, with any requested context. Combine it with `--limit 5` to stop after five matching logs.

With [shim output capture](#trying-interception-in-one-shell) enabled, you can use a joined caller’s ID to read a shared log. `--recent` searches that log once, even when several callers joined it. Search results identify the original execution so its byte offsets work across callers.

For agents, `--json` writes one JSON object per line. `offset` is the first byte of the line, `next` is the first byte after it, and `matched` distinguishes hits from context. Pass the last complete result's `next` to `--from` with that run ID to resume. An offset can start inside a line. Use `--tail` or `--from` separately. Multi-run, search, JSON and limited reads retain at most 16 KiB per displayed line. `truncated` flags excerpts, including a match late in a long line. Follow mode with these options waits for a complete line or the end of the run. Use a plain read to recover exact bytes.

The `xt_logs` MCP tool accepts the same filters as JSON fields, including `failed`, `ignore_case`, `target`, `workspace` and `first_per_run`. Try `{"recent":3,"failed":true,"tail":40,"json":true}` to inspect recent failures without a search term. Use a bounded request such as `{"recent":10,"search":"failed","ignore_case":true,"context":2,"limit":3,"json":true}`. For one run replace `recent` with `run`. Check `stdoutTruncated` before parsing the last line. Use successive reads instead of holding an MCP call open. The current grant applies to every result. `placement` is a separate request.

## Running without source transfer

Use `--no-source` to check a machine, use tools installed on it or process data already there. You can run it from any directory.

~~~sh
xt run -t box --no-source -- uname -sm
xt run -t box --no-source --fetch report.txt -- 'df -h > report.txt'
xt session -t box --no-source -- bash -i
~~~

A local command uses your current directory. A native worker uses `<work_dir>/<workspace>/s<slot>/machine`, a separate directory beside the Git checkout. The workspace defaults to `machine`. Crosstown creates the directory if needed. It skips repository discovery, source overlays, project tool inference and checkout cleanup. It still sends your command, setup and configured environment. `XT_COMMIT` is empty and `XT_DIRTY` is `0`. Normal spending, timeout and output rules apply.

**Files in the worker directory persist on that machine.** Other jobs on the same workspace and slot can read or change them. Use a fresh workspace for unrelated data. A workspace name does not isolate jobs or guarantee the same slot. A disposable rental loses its files when it ends. To hold an owned slot across commands, use a lease.

~~~sh
(
  lease=$(xt lease -t box --no-source --workspace diagnostics --ttl 5m) || exit 1
  trap 'xt release "$lease"' EXIT
  xt exec "$lease" -- 'uname -a > system.txt'
  xt exec "$lease" --fetch system.txt -- 'df -h >> system.txt'
)
~~~

Look for `cap:no_source` in [target capabilities](#choosing-a-target). Remote execution needs a matching native `xtd`. CI and command-only executors need a source tree. You can still select machines with tags and explicit `--need tool:NAME` requirements. Omit `--ref`, `--dirty`, `--files`, `--input`, `--keep` and `--need project-tools`. A lease keeps its source choice for its lifetime. `xt exec --sync` and `xt watch` require source.

## Running with selected files

Use `--files` when you only need a script and its data, or when the directory has no repository. Repeat the flag for each file, directory or glob. The paths are relative to the directory where you start `xt`. Quote globs so Crosstown expands them.

~~~sh
xt run -t box --files analyse.py --files 'samples/**/*.csv' \
  --artifact tables=summary.csv -- python3 analyse.py
~~~

Crosstown copies the selection before queueing. A local run works in a temporary directory. Each local shard gets a separate copy of the same inputs. Use `--fetch` or [named artifacts](#test-results-and-artifacts) to keep outputs. The original directory receives no edits from relative writes inside the copy. The command still has the permissions of its OS account.

- A directory includes its nonhidden descendants. `*` and `?` match within one path component. A single `**` matches across directories. Name a hidden component explicitly. For example, `--files .tool-versions` includes a toolchain pin.
- **Git ignore rules do not apply.** Review the matches, including generated files. Every selection must match at least one regular file. Overlapping selections include a file once. Crosstown rejects absolute paths, `..`, links selected as inputs, repository metadata and secret-looking names. It cannot identify secrets by content.
- The transport packs the selected bytes and executable bits into a temporary parentless Git snapshot. Git must be installed on the submitting machine. It creates no repository in your directory. `XT_DIRTY` is `1` and `XT_COMMIT` is empty. The default workspace is `files-` followed by the directory name. Workers can keep ignored build caches across runs.
- Owned machines accept selected files by default. A provider also requires `--dirty` and permission to receive uncommitted work. A target that requires commits or adds its own source overlay is ineligible. GitHub and CircleCI reject selections under `.github/workflows` and `.circleci`. CircleCI adds its generated job configuration.
- `--files` cannot be combined with `--ref`, `--dirty=tracked`, `--keep` or `--input`. The signed run record includes the payload ID, file count and byte count. The counts cover your selection before connector configuration is added.

## Sending submodules and Git LFS files

An explicit remote run sends a parentless snapshot. Check that the destination can receive the contents of every private dependency and large file before submitting it. The same rules apply when a lease takes or refreshes a snapshot.

- **Submodules** arrive as ordinary directories. For a working tree, Crosstown includes edits and nonignored untracked files inside each initialized module. Untracked secret-looking files inside a module stop the transfer. `--dirty=tracked` also refuses ordinary untracked files. `xt watch` follows edits even if local Git settings hide them from the parent’s status.
- **Pinned revisions** use each commit recorded in the selected tree, including nested pins. Each module must have a local checkout and the pinned objects. Crosstown never runs `git submodule update`. It refuses undeclared or untracked embedded repositories. Stage an intentional removal in the parent.
- **Git LFS** files marked `filter=lfs` by the selected tree’s `.gitattributes` use the [standard v1 pointer format](https://github.com/git-lfs/git-lfs/blob/main/docs/spec.md). Crosstown verifies the size and SHA-256 of each referenced object in the local Git LFS cache before including the bytes. Fetch missing objects on the submitting machine. Extended pointers and custom storage locations are unsupported.

```sh
xt run -t box -- 'make test'              # use local edits
xt run -t box --ref HEAD -- 'make test'   # use committed pins
```

The worker needs no submodule credentials or LFS server access for checkout. Its snapshot contains tracked `.gitmodules` files and full-size Git blobs, so review URLs, provider size limits and free disk space. Git retains snapshot objects locally until they become eligible for normal garbage collection. Use an in-place target for commands that need nested Git metadata or the original LFS pointers. Intercepted commands stay local when the snapshot contains submodules or LFS-filtered files.

## Using Jujutsu

Run `xt` from a Git-backed Jujutsu workspace with `jj` and `git` on the submitting machine’s PATH. This works for colocated repositories, private Git stores and additional workspaces. The worker receives a parentless Git commit and needs no Jujutsu installation for checkout.

~~~sh
xt run -t box -- cargo test
xt run -t box --ref '@-' -- cargo test
xt watch -t box -- cargo test
~~~

The first command asks Jujutsu to refresh `@`. This can record a normal Jujutsu snapshot in the local operation log. Crosstown uses a temporary Git index during the refresh so separately staged edits stay staged. `XT_COMMIT` identifies the source revision. `XT_DIRTY` is 1 for a nonempty working change or a working merge. See the [Jujutsu CLI reference](https://docs.jj-vcs.dev/latest/cli-reference/) for revision queries and `jj git root`.

The second command selects the parent of `@`. A revision must resolve to exactly one real, conflict-free commit. To run a changed `@`, omit `--ref`. The usual dirty-tree policy applies. New paths relative to a parent count as untracked for `--dirty=tracked` and the secret-name checks. Review tracked files and overlays before sending them.

Jujutsu controls which files are in `@`. Check `jj status` if it reports skipped files, a stale workspace or a conflict. Crosstown refuses to transfer a working copy with a snapshot warning or unresolved conflict. A shim also checks for omitted nonignored files and sparse checkout differences before moving a command. An incomplete match keeps the command here. Run merging is disabled in Jujutsu workspaces.

## Named run secrets

On an owned local or native SSH target, an explicit run can load a named environment variable from the caller's macOS Keychain or Linux Secret Service. Supply the value on stdin, for example from a password manager or a private file outside the checkout. The command reads the bytes exactly, including a trailing newline. Values must be nonempty UTF-8 without NUL, up to 16 KiB each and 64 KiB combined.

~~~sh
xt secret set NPM_TOKEN < "$HOME/.private/npm-token"
xt run -t laptop --secret NPM_TOKEN -- npm ci
xt secret remove NPM_TOKEN
~~~

For commands that always need a secret, set `secrets = ["NPM_TOKEN"]` in that target's configuration. Only put names in the config. You can add individual names with `--secret` on `run`, `exec` or `watch`. Specify the SSH target directly when adding names beyond its list. Watch requires an explicit target for `--secret`. The client checks each name against the agent's grant before reading any value. It supplies values to setup and the command via the private environment file. SSH delivery uses the native worker's input stream. Automatic movement excludes SSH targets configured with secrets. This mechanism is unavailable to interactive sessions, CI dispatch and rented targets.

An [external executor](docs/external-executors.md#provider-secrets) can instead bind names from its own provider's vault. Set `provider_secrets` on that target, then request a permitted name with `xt run -t batch --need cap:provider_secrets --secret PACKAGE_KEY -- make dependencies`. The provider receives the names and resolves them in the job. In the console, select the target under **New work** and check the optional names for this run.

Only run trusted code with secrets. A program can print its environment, put it in a report or send it elsewhere. Crosstown does not redact arbitrary command output. Local processes run as your OS user and can still access resources permitted to that account. Never put the value in command arguments. See [device trust](docs/device-trust.md) for the limits of agent grants.

## Test results and artifacts

~~~sh
xt run -t laptop --junit 'reports/*.xml' --fail-on-test-failures \
  --artifact 'coverage=coverage/**/*.html' -- make test
xt results RUN --json
xt artifact RUN coverage
xt artifact RUN coverage --out exported-coverage
xt record RUN > run.json
xt verify run.json
~~~

Replace `RUN` with the ID on stderr or in `xt ps --all`. Results also work with `xt exec` and `xt watch`. The runner reads JUnit XML where the command wrote it and returns the counts and first message for each failed case. To copy the XML too, declare it as an artifact. Files that already exist can match, so clear stale reports before running a suite. Each `--junit` and `--artifact` pattern must match. A target's `results = ["reports/junit*.xml"]` is optional unless `--fail-on-test-failures` needs a report.

If the command succeeded, `--fail-on-test-failures` changes its exit to 1 on a failed or errored case. A collection error changes a successful exit to 125. A nonzero command exit survives either condition. The report includes the original exit. `xt results` exits 125 on collection errors and shows any partial results.

Use quoted globs relative to the command directory. Patterns support `*`, `?` and one `**` path component. Hidden components need an explicit leading dot. Parent traversal, `.git`, `.jj` and symlinks are excluded. By default the per-run limits are 128 reports totalling 32 MiB, 10,000 failure details, 128 artifact files totalling 128 MiB and a 4 MiB manifest. Named files go under `xt-out/RUN/artifacts/NAME/`, preserving the matched paths. With `--out` the supplied directory replaces `xt-out/RUN`. When both `--fetch` and `--artifact` are used, ordinary fetched files go under `fetched/` alongside `artifacts/`. Keep these directories out of Git and watch inputs. `xt artifact` checks the sizes and SHA-256 digests before printing the directory or exporting to a new one.

For larger named outputs, an [optional S3-compatible artifact store](docs/artifact-stores.md) lets local and owned native workers send up to 1 GiB straight to your bucket. `xt results` shows the location and `xt artifact` verifies the download on first use. Ordinary `--fetch` paths still come back over the command transport.

SSH collection needs a matching native `xtd`. CI collection needs Python 3 on the runner. Refresh the GitHub workflow with `xt setup github` before using it. The provider may temporarily store the result bundle. Treat returned files and test messages as potentially sensitive. The [record guide](docs/device-trust.md#signed-run-records) explains the signature and its limits.

## Sharding a test command

~~~sh
xt run --shard 4 -- cargo nextest run --partition 'hash:{shard}/{shards}'
xt results GROUP --json
~~~

Use a runner that can partition its own tests. Both placeholders are required in the command. Each of 2 to 64 parts goes through admission independently. A part can wait for a slot while another runs. The group takes no slot and adds no charge. SSH parts using the same payload settings share one snapshot. Local parts share the working directory, so give each its own files, for example `--junit 'reports/part-{shard}.xml'`. Use the same placeholders in `--artifact`, `--fetch` or `--keep`. Each part gets `XT_SHARD` (starting at 1) and `XT_SHARDS`. With `--out DIR` each writes to `DIR/part-N`.

The group exits with the highest numeric status. Its summary adds each part's counts in partition order. If the combined diagnostics exceed 2 MiB, the group reports how many were omitted. Use the child IDs in `xt results GROUP` to inspect individual logs, reports, charges and artifacts. `xt cancel GROUP` stops the group. `xt cancel CHILD` stops only that part. `xt ps --all --json` uses shard index zero for the group.

## Keeping a local or SSH slot

Use a lease to keep the same slot and working directory between commands. A lease holds capacity even between runs. Use the same client version and state directory for all the callers sharing a queue. Older clients do not see idle reservations.

```sh
(
  lease=$(xt lease -t laptop --ttl 1h --idle 15m) || exit 1
  trap 'xt release "$lease"' EXIT
  xt exec "$lease" -- cargo test --lib
  xt exec "$lease" --sync -- cargo test --test integration
)
```

Each command gets a new `XT_RUN`, log, timeout and exit code. `XT_LEASE`, `XT_SLOT` and `XT_SLOT_DIR` stay the same. Local commands use the directory where you acquired the lease and see local changes immediately. Remote commands use the corresponding checkout directory or the [worker directory](#running-without-source-transfer) for a `--no-source` lease. Use `--fetch`, `--out`, `--env` and `--timeout` as for `xt run`. Use `--tty` for an interactive command with a single terminal stream. Command setup runs each time. For shell variables that persist, use a session.

A second simultaneous command on a busy lease exits 125. The idle clock starts again when the command finishes. The hard deadline starts at grant and stops even a running command. `xt release <lease-id>` cancels a busy command and waits for cleanup. If the client dies, the local supervisor stops the group. A waiting client or `xt reconcile` can then confirm cleanup. `xt unhold <target>` and the older `xt release <target>` both lift a target hold.

### Tie a lease to a running client

Run `xt lease -t laptop --foreground --ttl 1h --idle 15m` in one terminal. It prints the lease ID and stays open. In another terminal with the same state directory, run `xt exec LEASE_ID -- cargo test`. Press Ctrl-C in the first terminal or run `xt release LEASE_ID` to stop the current command and give back the slot. In scripts, use the ordinary `lease=$(xt lease ...)` form above if the command needs to return immediately.

The foreground process renews the lease every two seconds. If the process dies or stops renewing for ten seconds, the supervisor stops any running command. Renewal cannot extend the hard lifetime or reset the idle timer. A laptop going to sleep or losing its network connection can therefore end a foreground lease. After a broken connection, check `xt leases --all` and `xt reconcile LEASE_ID` before deciding whether to run anything again.

`xt watch` uses this lifetime automatically. Only the watcher can start commands on its slot, including between runs. `xt leases` and the console distinguish watch and foreground leases. Use `xt session` for a terminal you can leave and resume.

### Keeping an SSH checkout

Use an owned SSH target with a matching native `xtd`. Start in a Git checkout or a [Jujutsu workspace](#using-jujutsu). The lease captures the selected tree and configured overlays. It refuses untracked files with recognised secret names. Review tracked files and overlays yourself. The first command sends that snapshot to the host.

~~~sh
(
  lease=$(xt lease -t box --ttl 1h --idle 10m) || exit 1
  trap 'xt release "$lease"' EXIT
  xt exec "$lease" -- cargo test --lib
  xt exec "$lease" --tty -- bash -i
  xt exec "$lease" --fetch result.txt -- 'cargo test --lib > result.txt'
)
~~~

Commands reuse the remote checkout, including edits made there. **`xt exec --sync` replaces the checkout with your current local snapshot.** It discards remote edits to tracked files and removes nonignored untracked files. Fetch anything you want to keep first. Ignored build caches normally survive. An uncertain checkout requires an explicit sync before the next command.

The host holds the slot and enforces the deadlines independently. Keep all clients sharing a host on native workers. An older shell worker cannot see these locks. If the host stops responding during release, the lease stays unresolved. Restore the original destination and retry `xt release "$lease"` or run `xt reconcile`.

### Sharing an SSH worker between computers

For an owned SSH machine used from several computers, [configure the worker queue](docs/worker-queue.md). Place a `queue.toml` policy in a dedicated worker directory and enable `worker_queue = true` on every caller. The worker orders requests, accounts for active leases and offers a specific slot before checkout. The client still chooses between targets. Use `--need cap:worker_queue` to select a configured queue. A worker owner can [require an offline container](docs/worker-queue.md#require-a-runtime-on-the-worker) for every caller. This mode needs native `xtd` and trusted SSH access. An enrolled worker can [require signed launches](docs/worker-queue.md#require-signed-launches) from devices and scoped agents. Use `--need cap:signed_worker` to select those targets. A member can [sync roster changes](docs/worker-queue.md#automatic-roster-sync) without starting a job by running `xt targets --probe NAME`. For maintenance, [drain the worker](docs/worker-queue.md#drain-a-worker-for-maintenance) to close registration while existing work finishes.

### Watching a working tree

~~~sh
xt watch -t laptop --ttl 2h --idle 30m --timeout 5m -- cargo test --lib
~~~

The first run starts as soon as the lease is ready. The watcher polls roughly once a second and waits for a short pause in edits. It checks the Git working tree, including untracked files that Git lists, or refreshes Jujutsu’s working-copy commit. An edit during a test triggers another run after the test finishes. Failing tests keep the watcher alive. Keep generated output in ignored paths to avoid a loop.

On SSH each run syncs the current snapshot, replacing edits in the remote checkout. Each invocation gets a separate run ID and timeout. The default lease lasts up to an hour and expires after 15 minutes between commands. Use Ctrl-C to stop watching and release the slot. Expiry or a release between runs returns the last command's exit code.

### Resuming a terminal

```sh
xt session -t laptop --name debug --ttl 8h
# Press Ctrl-] to detach. From another shell on this machine
xt sessions
xt attach debug
```

With no program, the session opens your shell. Use `xt session -t laptop --name build --detach -- cargo test` to start in the background and print the lease ID. Attach by name or ID. One client at a time can attach. Exiting the shell, the program finishing, hard expiry or releasing the lease ends the session. Set `sessions = false` on a local, SSH or [paired worker](docs/direct-worker.md#keep-a-terminal-running) target to disable new sessions.

The matching `xtd` beside `xt` owns the terminal. When both input and output are interactive, `xt attach` rebuilds the shell and full-screen view from the log and recorded window sizes. It restores colours, cursor position, application arrow keys and bracketed paste before taking input. On the originating machine it also restores up to 1,000 rows of plain scrollback. The display is limited to 200 rows by 500 columns. Large logs take longer to read, and applications using graphics, mouse tracking or uncommon terminal modes may need a redraw. Pipes and `TERM=dumb` keep the last MiB of transcript followed by live bytes.

The [browser workspace](docs/local-submission.md#attaching-a-terminal) can rebuild a screen from earlier output and recorded window sizes. Reopening the same session in the same tab after detaching normally needs only the new output. If a paired worker corrects the layout of earlier output, the browser rebuilds the screen. Terminal output, including echoed input, is saved with the run and visible to anyone with access to its logs or the local console. Use a private state directory. Members and scoped agents can use leases and sessions on local machines, owned SSH hosts and paired workers. When using an agent key, use the same key for every command on the lease. Its expiry caps the lifetime of the lease.

For a remote dev server, run `xt session -t box --name dev --detach --port 3000 -- npm run dev` and open `http://127.0.0.1:3000` locally. Use `--port 8080:3000` to listen locally on 8080 instead. Repeat the option for more ports. In the [browser workspace](docs/local-submission.md#in-the-browser) choose **Start a terminal session** and enter mappings under **Forward TCP ports**. Both ends use IPv4 loopback. Other processes on your machine can connect, so protect sensitive services. Port forwarding continues while detached. End it with `xt release <lease-id>` or exit the session.

Use `xt attach NAME` in the original state directory. On a direct worker with `cap:shared_sessions`, you can also [share a terminal with another device](docs/direct-worker.md#share-a-terminal-with-another-device). Start with `xt session -t studio --detach --share DEVICE_PUBLIC_KEY -- bash -i`. On that device use `xt sessions -t studio` and `xt attach -t studio LEASE_ID`. Both callers must be allowed by the worker. Sharing gives the invited device access to both screens, recent output and the keyboard. On your return, the worker supplies any window changes made by the other device. Wait for the local transcript to catch up before typing. Leave out `--share` to keep a session private.

The local session owner follows the host transcript and resumes at its byte offset after an output disconnect. A lost keyboard connection can be replaced with `xt attach`. Input with an uncertain outcome is never replayed. Losing the session owner itself requires cleanup through `xt reconcile`. Remote terminals reject explicit `--env` and filter recognised credential names from `pass_env`. Sign into tools on the remote host if necessary.

## Choosing a target

Use `xt targets --json` to inspect the connectors before choosing where to run. A capability requirement uses `--need cap:<name>`, such as `--need cap:live_log` for streamed output or `--need cap:keep` to keep artifacts for another command. You can combine requirements, for example `xt run --need trust:own --need runtime:host -- cargo check`. A configured tag cannot override a connector's declared trust, runtime or features. The `dirty_tree` capability describes support for sending changes. The usual dirty-tree permission checks still apply.

A target can set `runtime = "container"` to require a container or VM, or `runtime = "vm"` to require a VM. Crosstown rejects the configuration if the connector cannot meet that minimum. A command's `--need runtime:container` still matches only a container. For [external jobs with network restrictions](docs/external-executors.md#outbound-network-policy), use `--need cap:offline` to require a target configured to deny all outbound traffic. Network enforcement is the provider's responsibility.

On x86-64 Linux with KVM, the experimental [disposable VM target](docs/virtual-machines.md) boots a verified private copy of an owner-approved raw disk. It sends a snapshot over virtio, with no host mounts or network interface. Use `--need runtime:vm --need cap:offline` to select a VM with offline enforcement. Local targets and [owned workers](docs/virtual-machines.md#run-on-an-owned-worker) reserve the entire guest shape. Workers select the disk and executable from their own policy and require a shared queue. Hardware trials are outstanding.

To run a clean Linux job on this machine use [a local container](docs/containers.md). Each command gets a disposable checkout of the queued snapshot. Set `egress = []` to disable outbound networking and use `--need cap:offline` to require that policy. The [example target](examples/container/target.toml) takes an image already present on a local Docker engine. The default requires a cached image. To allow [downloads on demand](docs/containers.md#approved-image-downloads), the owner pins a registry manifest alongside the expected image ID.

For an [owned SSH or paired worker](docs/containers.md#run-on-an-owned-worker), use `runtime = "container"`, a pinned `image` and `egress = []`. The worker owner configures the local engine and approved images. The worker checks the image or approved download plan before receiving source and verifies the image again before launch. Container jobs use disposable checkouts and cannot take leases.

For [SSH and tailnet devices](docs/connections.md#ssh-and-tailnet-devices), use `xt discover ssh --inspect ALIAS` or **Detect platform** in Connections before saving. This reads the platform over SSH and checks for a matching local worker without uploading it.

Local, SSH and paired worker targets are owned machines. Oracle rents a host. GitHub Actions and CircleCI execute one provider job per request. Their command output arrives after the job ends. CircleCI's Docker executor offers a container runtime. A machine probe or resource request over SSH needs a helper for the host platform.

### Included minutes only

Set `included_only = true` on a shared provider to refuse jobs beyond its local allowance, including a named target or `--paid always`. Use the same `included_minutes` on all targets in the pool. The per-target `minute_rate` determines how many units each running minute consumes. Both placement and the final slot claim enforce the restriction. An adapter that already requires included minutes retains that protection regardless of this setting.

The [runner picker](docs/connections.md#choose-a-runner) supplies hardware tags for known Tesser, Blacksmith and Depot labels. Review the minute multiplier before enabling dispatch. **Runner setup** can verify a project App and download the workflow generated by `xt setup github`.

The [Tesser Actions example](docs/tesser.md) uses this policy with a project GitHub App, a two-vCPU runner and no automatic placement. The example starts with zero minutes. Confirm the actual available credit and provider-side limits before assigning a local allowance. It does not create direct SSH rentals.

### External machine providers

To rent a machine through a provider without a built-in adapter, use `kind = "external"`. [External machine providers](docs/external-machines.md) describes the versioned JSON protocol, the declarative CLI configuration, spending limits and recovery. Both forms require an SSH host with native `xtd` and provider-enforced expiry. By default each command gets its own machine. An optional [warm pool](docs/warm-pools.md) can reuse a bounded rental for sequential commands from the same workspace and principal. It starts only with `xt warm TARGET`. Idle time counts against the allowance. Use `--need cap:watchdog` to require an [independent watchdog on the image](docs/rental-watchdog.md) that can stop the rental if its holder disappears. For equivalent sizes or regions, [ordered fallback offers](docs/external-machines.md#trying-another-size-or-region) let the provider report unavailable capacity before any machine is requested. External machines can only use included minutes while live cleanup verification is outstanding. A lost reply keeps the slot and budget reserved until the provider confirms cleanup.

When the provider returns a dynamic SSH port and host keys, [pin the endpoint for each rental](docs/external-machines.md#pin-ssh-keys-from-the-provider) and select it with `--need cap:pinned_ssh`. In a group, Crosstown can [try another provider](docs/external-machines.md#when-a-whole-provider-is-full) when all of the selected provider's offers report no capacity. It rechecks placement after the inventory call. A failed or ambiguous check stops the request.

### External command providers

If a service accepts commands through an API, use [an external executor](docs/external-executors.md) with `kind = "executor"`. Its local adapter sends one snapshot and command, then returns logs, test reports and selected files. It uses the same tags, included-minute reservations and offer selection as an external machine. It requires no SSH login. `xt reconcile` checks pending charges, `xt sweep` can release confirmed terminal jobs and `xt cancel` can stop a running job.

### Matching capability tags

Use the same tags on a local machine, an SSH host, a rented machine or a CI runner. Set them in [Connections](docs/connections.md#label-a-connection), pass `--set tags=render,pool=west,sdk=16.10` to `xt connect` or add this line to the relevant target sections.

```toml
tags = ["render", "pool=west", "sdk=16.10"]
```

```sh
xt run -t builders --need render --need pool=west --need 'sdk>=16.2' --need 'sdk<17' -- make test
xt lease -t builders --need 'xcode>=16.2' --need simulator.ios=18
```

Use a `providers` section for tags shared by all the targets of one provider. This example describes two different runner images with a common SDK.

```toml
[providers.studio]
tags = ["pool=west", "sdk=16.10"]

[targets.small]
kind = "github"
provider = "studio"
repo = "you/xt-runs"
runs_on = "studio-small"
tags = ["size=small"]

[targets.large]
kind = "github"
provider = "studio"
repo = "you/xt-runs"
runs_on = "studio-large"
tags = ["size=large", "render"]
```

The lookup uses the target's existing `provider` value. When omitted, it uses the connector name, such as `[providers.github]`. Keep existing provider names in place because they also identify CI billing pools. Adding the shared tags section alone leaves the ledger unchanged. Shared and target tags combine, so declare only facts true for all the provider's targets in the shared section. Put image-specific versions on each target. `provider_tags` in `xt targets --json` shows the inherited subset.

A bare name asks for presence. `pool=west` matches the string exactly. `sdk=16` matches numeric versions in the 16 series and `sdk==16` requires the exact value `16`. Range comparisons use dotted numbers, so `16.10` comes after `16.2`. Quote comparisons in the shell. If a target advertises several SDKs, one version must meet every bound for that SDK.

`xt targets --json` lists labels set directly on each machine in `target_tags`. The combined `tags` field includes these, inherited labels and platform metadata. Look in `observed_tags` for measurements and `capabilities` for connector guarantees. The [workspace inspector](docs/console.md#inspect-a-target) shows each source separately. Labels describe the environment you expect. Keep them in sync with the machine or runner image. A configured match is sufficient for a generic tag. When it is absent, a supported detector can supply a fresh match on local and native SSH targets. Use `tool:` for mandatory measurement. Labels never grant connector features, trust or permissions.

For example, `xt session -t builders --need pool=west --port 8080:3000 -- npm run dev` applies two filters. The `pool=west` label can come from the machine or its provider. Port forwarding requires an owned worker whose connector advertises `cap:ports`. Setting `tags = ["ports"]` cannot enable forwarding. If no eligible worker remains, the command is refused before it runs.

### Choosing a machine by software

```sh
xt targets --probe here
xt targets --probe box
xt targets --json
xt run -t builders --need tool:node@22 --need tool:git -- npm test
xt lease -t builders --need project-tools --ttl 20m
```

Replace `here`, `box` and `builders` with your target and group names. The CLI, MCP target list and dashboard show the latest check and when it arrived. Automatic SSH checks ask only for the tools needed by waiting jobs. An explicit probe asks for the full inventory. A new SSH destination hides the old report. Refreshing capacity alone leaves the inventory timestamp alone.

By default a `tool:` requirement needs a verified installed version on a local, SSH or paired native worker. A matching tag cannot satisfy it. Omit the version to accept any detected release. Numeric versions match complete components, so `22.1` matches `22.1.4` and excludes `22.10`. Rust also accepts `stable`, `beta` and `nightly`. Repeat `--need` to combine constraints. `xt logs --placement RUN` shows requirements, observations and refusal reasons.

An owner can enable [tools on demand](docs/toolchains.md) with `toolchains = true` and a catalogue on that machine. [Register another tool](docs/toolchains.md#register-another-tool) to check an installed executable or offer a checksum-pinned package. For example, `--need tool:acme-build@3 --need 'acme-build>=3.2'` asks for a measured 3.x release from 3.2 onwards. Only explicit jobs and leases can select an approved package. `xt targets --probe` lists available versions separately and downloads nothing. Use `--need cap:toolchains` to require this capability. Intercepted commands keep using installed software.

Direct commands such as `cargo test`, `npm test` and `xcodebuild` pick up the corresponding tool's version from the repository root. SSH runs read the selected snapshot, including `--ref` or the lease's tree. An incompatible pin keeps intercepted commands local. A simple `nice -n 15 cargo test` keeps the same project pin and command class as `cargo test`. The priority setting stays on the command. Use explicit requirements for other shell wrappers and additional tools. Provider jobs keep their workflow environments.

Use `--need project-tools` for all supported pins together, including at lease acquisition. Crosstown reads the following files.

- `.tool-versions` with a single version per line. `mise.toml` and `.mise.toml` accept string versions or a `version` field under `[tools]`.
- `rust-toolchain.toml` or `rust-toolchain` for Rust.
- `.nvmrc`, `.node-version`, `.python-version`, `.ruby-version`, `.java-version`, `.go-version`, `.swift-version`, `.xcode-version`, `.bun-version`, `.deno-version` and `.zig-version` for numeric versions or prefixes. Multiple pins for the same tool must agree.
- With `project-tools`, explicit string versions on features in JSON `devcontainer.json` or `.devcontainer/devcontainer.json`. This checks host tools without launching a container.

Built-in names are `git`, `node`, `python`, `go`, `rust`, `cargo`, `ruby`, `java`, `clang`, `cmake`, `swift`, `xcode`, `docker`, `podman`, `bun`, `deno`, `zig`, `dotnet` and `browser`. Unsupported version expressions, missing programs and failed checks cannot satisfy requirements.

For `tool:browser` the probe looks for [Chrome Headless Shell](https://developer.chrome.com/docs/automation-and-testing/headless-chrome-shell) (`chrome-headless-shell`, then `chromium-headless-shell`) on PATH and reads its version. It skips desktop browsers and private package caches. A version check cannot tell whether your runner has its own dependencies. Use a tag for a different browser or a preconfigured test image.

Use trusted PATH directories. The probe runs built-in or owner-approved version commands with a temporary home and stripped environment. It skips Crosstown shims and refuses repository executables. It measures active versions before setup and checks rustup's installed default without requesting downloads. A setup script or project-specific version manager may change what runs. Docker and Podman versions describe the clients. They do not establish daemon availability.

On SSH hosts, software discovery uses the target’s `env.PATH` if configured. Use absolute directories, `$HOME/bin` or `$PATH` for the remote login path. Both variables accept braces. Search paths that depend on a slot, setup script or other variables cannot be checked before admission. Discovery skips setup and ignores other job environment settings. After editing the path, check `xt targets --probe NAME` and verify the versions in `software.tools` against the project’s pins. A free slot alone cannot satisfy a tool requirement.

Placement refreshes observations older than 30 seconds for constrained work. It compares the active Xcode version even if other bundles are installed. OS versions, Xcode bundles, simulator runtimes and GPUs appear where detectable. On macOS the inventory reads available runtimes through the installed CoreSimulator executable. It skips Xcode’s first-launch wrapper to avoid triggering setup. If it cannot verify the list, it records the check in `unverified`. The probe does not provision toolchains or VM images.

## Sharing the local machine

Local and native SSH targets take either a number of slots or a table of class limits. The four counts below share a pool of six slots. An explicit `xt run` still takes a slot even when its class is `pass`.

```toml
[targets.here]
kind = "local"
slots = { build = 2, check = 1, test = 2, browser = 1 }
reserve = { mem = "1G", disk = "10G" }
agent_max_wait = "10m"

[intercept]
tools = ["just"]
```

Check `xt targets --probe here` before choosing a reserve. On macOS the memory figure counts free pages, so a large reserve can keep jobs waiting even when the OS could reclaim cached data. On Linux it uses available memory and takes cgroup v2 limits into account. Use `reserve.cpu` to leave cores free based on the one-minute load average. To request resources for one run, use `xt run -t here --need cpu:2 --need mem:1G --need disk:1G -- cargo test`. Sizes use powers of 1024. Reservations guide admission and do not enforce runtime limits.

A first build, check, test or browser command runs alone in its class. After that, `xt` budgets the highest measured peak of the last five matching runs on this target. An explicit memory request overrides the estimate. A request too large for the machine is refused. A temporary shortage makes the request wait for two healthy readings. SSH resource requests, reserves and class limits require a matching `xtd`.

Set `cache_key_files = ["Cargo.lock"]` on a machine target to prefer the free slot that last ran this workspace with the same dependencies. Paths are relative to the workspace root. Local runs hash the files at submission. Remote runs use Git blob IDs from the snapshot being sent. A missing input disables the exact match. The cache key guides routing only. A matching key never skips a command.

### Waiting for mains power or an idle console

To keep new work off a laptop on battery, set `on_battery = false` in its local target. For a shared machine, put the settings in [the worker's queue.toml](docs/worker-queue.md#wait-for-the-owner). A caller cannot set these options on a remote target. All three checks are off by default.

```toml
[targets.laptop]
kind = "local"
slots = 2
on_battery = false
idle_for = "10m"
hours = "19:00-08:00"
```

For a new target, open **This machine → When this machine can take work** in [the console](docs/console.md#add-targets), or preview the same settings in the terminal. Remove `--dry-run` to save.

```sh
xt add laptop --local --slots 2 --hours 19:00-08:00 --idle-for 10m --mains-only --dry-run
```

`hours` uses a daily 24-hour UTC clock. This example accepts new work from 19:00 up to 08:00 the next morning. At 08:00 the window closes. Leave it out for all-day availability. The two times must differ. The schedule stays fixed in UTC through changes to daylight saving time.

- On macOS the power check requires AC power. The idle interval starts over after system input.
- On Linux the power check requires an online `Mains` supply in sysfs and waits if a system battery reports discharge. For idle time, Crosstown uses [busctl](https://www.freedesktop.org/software/systemd/man/latest/busctl.html) at `/usr/bin/busctl` to read the [system idle hint and its monotonic timestamp](https://www.freedesktop.org/software/systemd/man/latest/org.freedesktop.login1.html). The interval starts when logind considers the system idle. Desktop support for reporting inactivity varies. Check your machine with `xt targets` before relying on this setting.

These settings apply to every new admission on the target, including your own explicit requests. A missing reading keeps work waiting. Check `xt targets` for the reason. Already running commands and open terminals continue. Use a target without the idle requirement for interactive work.

### Waking an owned worker

If an SSH or [paired worker](docs/direct-worker.md) supports Wake-on-LAN, add `wake` to its target in `targets.toml`. Leave it out to keep waking disabled. Use the MAC address of the worker's network interface and the broadcast address for its LAN. These examples use placeholder addresses.

~~~toml
[targets.studio]
kind = "ssh"
host = "builder@studio"
work_dir = "/srv/crosstown-trial"
tags = ["pool=build"]
wake = { mac = "02:11:22:33:44:55", broadcast = "192.168.40.255", wait = "45s" }
~~~

Run `xt run --need pool=build -- cargo test` to request that pool. `--need cap:wake` selects targets that advertise wake support. Adding a tag alone cannot enable it. On a different network, put an always-on [relay](docs/worker-queue.md#relay-a-wake-request) beside the sleeping machine and use `wake = { via = "office", wait = "45s" }` instead.

The client first checks eligibility and tries available machines. If the remaining choices are unreachable wake-enabled workers, it requests one wake at a time in placement order. A suitable worker that's busy or on hold keeps the request waiting. A connection failure can mean a network outage as well as sleep. Sending a packet never authorises a command. Placement checks the worker, software, permissions and capacity again. If it cannot confirm a suitable worker, the command stays unstarted. Inspection, PATH interception and reconnecting to a session never request a wake.

The sender uses UDP port 9 unless `port` is set. It accepts a private IPv4 LAN destination, `255.255.255.255` or loopback. The client shares a recent request for the same destination for 60 seconds. The wait for a fresh probe defaults to one minute and accepts `1s` through `10m`. This is separate from the initial connection check, contacting a relay, queuing for a slot and the command timeout. A new command can use a worker that came online after an earlier request timed out.

`xt targets` and the console show how wake is configured. Availability stays unknown until the worker reports capacity. Check `xt logs --placement RUN` for `decision.wakes`. Each entry includes the request time, relay name if used, whether a new packet was sent or shared, time to the first successful probe in milliseconds and any error. It omits the LAN addresses. These details also appear in the signed run record.

### Choosing between available targets

Crosstown first tries capacity that fits the current allowance. Among otherwise eligible candidates it prefers a matching cache key, then workspace affinity, then an owned machine. For included CI capacity, a larger remaining allowance wins. When overages are allowed and two jobs would both need one, Crosstown compares their maximum extra charges in USD. A known price ranks ahead of an unknown price. Agent and member budgets still require a price before spending.

When those factors tie, Crosstown prefers a target that needs no image download, then one with a matching installed toolchain. Crosstown then compares estimated start time, free slot count, priority and name. Set `start_time` on a provider for a common estimate or on an individual target to override it. This setting has no effect on timeouts or billing.

```toml
[providers.studio]
start_time = "40s"

[targets.fast]
kind = "ssh"
provider = "studio"
host = "builder@studio"
work_dir = "/srv/xt"
start_time = "5s"
```

Without an explicit estimate, local execution can start immediately. For other targets, the client uses the median of the last five observed starts within seven days, rounded up to seconds. A known estimate wins over a missing one. The clock starts when the connector begins work. For a worker it includes acquisition and helper preparation. A wake request adds the time from requesting the packet to receiving the first fresh reading, excluding any subsequent wait for a slot. For a job it stops at the first running report, so the polling interval can affect it. A job that finishes between polls supplies no start measurement. Failed launches, cancelled runs, shared followers and commands within existing leases are excluded. Changing a host, provider offer or runner invalidates earlier samples.

`xt targets --json` and the console show the estimate and its source. Each candidate in `xt logs --placement RUN` includes `startup`, `minimum_minutes`, `maximum_units` and `maximum_usd_micros`. The latter is null when a USD quote is unavailable. If an earlier waiter would use some of the same allowance, `after_earlier_waiters` shows the projection used for ranking. The actual reservation uses the balance under the queue lock. The signed record includes `startup_ms` when readiness was observed.

People go ahead of waiting agents. After `agent_max_wait` an agent gets the same priority as a person and keeps its original place. Environment markers such as `CLAUDECODE`, `CODEX_THREAD_ID` and `AMP_CURRENT_THREAD_ID` affect priority only. A signed agent key also limits the caller’s access.

`xt ps` shows why a request is waiting. For the full decision, use `xt logs --placement <run>`. It includes readings, limits, the selected slot and reasons for skipping other candidates. Each candidate’s `timing_estimate` shows the median wait and execution time from up to five recent completed runs of the same command in the workspace on that target. The report includes the sample count and most recent measurement time. Legacy runs with coarse timestamps and callers that shared someone else’s execution are excluded. SSH probes can install a helper, and the client reuses their recent reports.

On a memory warning, new local Cargo and Go commands default to `CARGO_BUILD_JOBS=1` or `GOMAXPROCS=1` if the caller has not set the variable. Under critical pressure the supervisor can pause the newest local agent build. It checks every two seconds and resumes the group when the reading drops below critical or becomes unavailable. One build can be paused per state directory. Tests, browser runs, checks and people's runs are exempt from pausing. `xt ps` shows a paused build, and the placement report includes its latest pressure action.

macOS uses its OS pressure level. On Linux the current policy treats 10% memory stall time over ten seconds as a warning. Critical pressure requires at least 25% stall time with less than 5% available memory. These are initial scheduling thresholds.

## Reconciling a provider allowance

If an account runs work outside Crosstown, `xt` can use the provider's bill when deciding whether a job fits. GitHub Actions supports this reading with a billing-enabled token. The project App credential lacks account billing access. Use the local ledger and an allowance that accounts for other users on App targets. Setting `billing` alone keeps the bill in `xt usage` for comparison. Enable `reconcile_usage` on the shared provider to use that reading for new jobs.

```toml
[providers.team]
billing = "org:example"
reconcile_usage = true

[targets.small]
kind = "github"
provider = "team"
repo = "example/private-runs"
runs_on = "ubuntu-latest"
included_minutes = 2000
minute_rate = 1
price_per_minute = "0.006usd"
```

These numbers illustrate a $12 pool expressed in units worth $0.006 each. Use your plan's actual allowance and rates. A runner costing twice the base price has `minute_rate = 2` and the same `price_per_minute`. Put all of the account's runners in one provider pool. They must share an API endpoint, billing identity, included allowance and unit price. The owner of every dedicated runs repository must match `org:NAME` or `user:NAME`. Keep existing pool names to preserve the link to earlier ledger entries.

GitHub draws eligible jobs and sandbox compute and memory from a shared value. Different runner prices make a simple sum of minutes misleading. See [GitHub Actions billing](https://docs.github.com/en/billing/concepts/product-billing/github-actions) and [billing usage permissions](https://docs.github.com/en/rest/billing/usage). Use a token with billing read access on each participating target. With reconciliation enabled, placement can read the monthly bill and repository visibility **before** asking whether to spend. These reads send no checkout or command.

### How the estimate works

1. Convert gross compute costs to the configured units. Count work in the pool's runs repositories separately from outside work. Exclude storage, sandbox snapshots and recognised free standard runs on verified public repositories. If visibility is unknown, count the work.
2. Take the higher of the local ledger total and the reported total for the runs repositories. Add outside usage. Subtract that sum and every outstanding worst-case reservation from the included allowance. Reported runs can overlap the reservations until settlement.
3. Keep the highest observed amount in each category for the UTC month. A smaller report or an unavailable API cannot restore those minutes. A new account, endpoint, set of runs repositories or month uses a separate snapshot. Refunds may take until rollover to change the estimate.

Run `xt usage --refresh small` to refresh this account and `xt left small --timeout 5m` to check a job. Refresh works for a target with provider usage reconciliation or an [Oracle allowance](docs/oracle-allowances.md). It preserves dispatch holds. Exit 0 indicates a current reading. Exit 1 returns a fallback report. With `--json` the full current report includes the updated account. Other accounts keep their saved readings. Placement and `xt left` share a two-minute reading and retry failed reads after 15 seconds. Without `--refresh` the local JSON report uses cached data. Neither `xt usage --month` nor the browser initiates a billing read. The current JSON report includes `allowances.team`. Each signed placement candidate records the estimate under `allowance`.

**Limits.** Without a successful reading, the client uses the local ledger and marks failed refreshes. Provider reporting delays, activity on other devices and work sharing a runs repository can hide usage. Use dedicated runs repositories. The estimate guides placement and approval quotes. It cannot enforce an account-wide limit on jobs submitted elsewhere. The local member and agent ledgers continue to track only Crosstown charges.

## Device trust

Read the [standalone threat model](docs/threat-model.md) before granting agent access, pairing another device or configuring an external adapter.

The local service verifies signed requests against a fresh connection challenge. The default uses a temporary key and the same OS account. See [device enrolment and pairing](docs/device-trust.md) for persistent keychain keys, signed rosters, the local protocol and current limits. Enrolment is optional. Reserve `XT_KEY` for signed credentials issued with `xt agent new`. A placeholder or revoked key fails authentication.

## Agents and spending approvals

After enrolment, issue each agent a key on the admin device. Capture the key privately and restrict its environment to the agent process. The example uses a group called `builders` and limits the grant to eight hours.

```sh
builder_key=$(xt agent new builder --targets builders --budget 5usd --expires 8h) || exit 1
XT_KEY="$builder_key" xt run -t builders --timeout 5m -- cargo test
unset builder_key
xt agent ls --json
```

An agent can list, use and release its own leases and reattach to its own sessions. Members can inspect and release agent work. Agents cannot lift target holds. Keep other credentials out of the shell that supplies the agent key. These checks assume a trusted OS account and configuration. See the [grant and session boundaries](docs/device-trust.md#agent-grants).

Set `price_per_minute = "0.01usd"` on a CI target to put a price on one billable unit beyond its included allowance. This is an example, so use the actual rate for the account. The client reserves the maximum before dispatch. An unconfirmed receipt keeps its reservation. `xt agent ls` shows each key's settled and reserved amounts.

For a CI target with a minimum billable duration, set `minimum_minutes = 10` in the same target table. A nonzero duration rounds up to whole minutes, with the minimum applied before the target's rate multiplier. A job confirmed never to have started costs zero. The spending request includes the minimum period. A change to that minimum invalidates a previous approval even when the maximum amount stays the same. `xt left TARGET --timeout 5m` shows any minimum and the maximum overage at the configured price. When checking several runs against the same pool, it applies the remaining allowance in the order listed.

To issue repeatable grants, add an agent template to your user config. This example assumes `builders` already exists. The member and team sections are optional.

```toml
[agents.builder]
targets = ["builders"]
budget = "5usd"
period = "monthly"

[members.matt]
devices = ["local"]
team = "tools"
budget = "20usd"

[teams.tools]
budget = "50usd"
```

Use `xt agent new builder --expires 960h` to issue the configured grant. Explicit flags override the template. `--period monthly` resets the allowance at the start of each UTC month. The default is `lifetime`. Changing a template leaves existing signed keys unchanged.

Member and team limits apply to paid CI jobs submitted directly and through an agent on the same billing device. Use `local` or the device's 64-character public key. Once members are configured, paid CI needs a member assignment and a price. Every client sharing a budget must use the same trusted configuration and state directory. Separate devices do not pool their ledgers. Oracle rental budgets remain separate.

To ask before paid CI, pass `--paid ask`. Exceeding any applicable limit also requires a decision. In a member shell on the issuing device, use `xt ps` and `xt logs --placement <run>` to inspect the request. Use `xt approve <run>` or `xt approve <run> --deny`. Approval covers that run alone. Revoke a key with `xt agent revoke builder`.

During review, `xt logs --placement RUN` shows the proposed target, the remaining included minutes when applicable and why Crosstown skipped alternatives. For example, an owned worker may have a free slot but too much CPU load. Crosstown releases the slot while you decide. If the worker becomes available during review, Crosstown can use it after approval without starting paid CI. A changed quote needs a fresh decision.

Agent credentials are scoped within the client and local service. A tool running as the same OS user still has that account's filesystem access. See [agent grants and limits](docs/device-trust.md#agent-grants) before enabling this for other callers.

Use `xt usage --json` for current spending and pending reservations, or `xt usage --month 2026-12` for one UTC month. Combine both flags for JSON history. These reports use the local ledger and group the same runs by agent key, member, team, target and provider. Avoid adding across groups. They show warm-pool reservations and billed minutes separately within the totals. Shared Oracle sessions use their own currency and appear in plain `xt usage`. An open CI reservation reduces available funds across a month boundary until the charge settles in the start month. The plain `xt usage` command still checks provider usage.

### Agent skill

Run `xt rules` for the [execution and recovery guide](docs/agent-rules.md) included with this build. With a signed agent credential, `xt rules --json` adds that grant's expiry in Unix seconds, budget period and limit. The `usage` object holds settled spending, pending reservations and the run count from the same ledger as `xt agent ls`. Amounts are millionths of a US dollar. On another device `usage` is null. A member without a grant sees the guide with `agent` set to null. The report omits credentials, granted secret names and other agents' activity.

The [Crosstown skill](skills/crosstown/SKILL.md) is a short guide for Claude Code, Codex, Amp and other agents using `xt`. It starts with the installed client's help, then covers command placement, scoped grants, leases and recovery after an interrupted command. A launcher supplies the credential separately. The skill grants no access and starts no services.

## Connecting an MCP client

Use `xt_connections` to explore setup fields and `xt_connect` to [propose a target for review](docs/connections.md#agent-requests). For a visible saved target, `xt_reuse_connection`, `xt_edit_connection` and `xt_disconnect` propose changes for review. The member supplies trusted local paths and saves the target. Existing grants stay unchanged.

Launch `xt mcp --require-agent` in the repository. Supply that agent's `XT_KEY` from the launcher's secret store. Give each agent a separate process. Point the client at the same `XT_CONFIG` and `XT_STATE_DIR` you used to issue its grant. Use an absolute path to your chosen binary if you have multiple builds.

~~~json
{
  "mcpServers": {
    "crosstown": {
      "command": "xt",
      "args": ["mcp", "--require-agent"]
    }
  }
}
~~~

For Amp, follow [Using Crosstown with Amp](#using-crosstown-with-amp).

Without `--require-agent`, starting the server with no `XT_KEY` gives the client your member access. A malformed, expired or revoked key fails. Only connect trusted clients. These tools can run arbitrary commands on allowed targets, with the same OS permissions and isolation as the CLI.

| Task | Tools |
|---|---|
| Read the rules and this agent's grant usage | `xt_rules` |
| Find capacity and inspect the queue | `xt_targets`, `xt_ps` |
| Execute or cancel | `xt_run`, `xt_cancel` |
| Hold a slot for repeated work | `xt_lease`, `xt_exec`, `xt_leases`, `xt_release` |
| Start and list detached terminals | `xt_session`, `xt_sessions` |
| Read output and records | `xt_logs`, `xt_results`, `xt_artifact`, `xt_record` |

For [selected inputs](#running-with-selected-files), call `xt_run` with `{"target":"box","files":["check.py","data/*.csv"],"command":["python3","check.py"]}`. The optional `dirty` boolean permits those files on a provider and requires a nonempty `files` list.

For example, call `xt_run` with `{"target":"laptop","command":["cargo","test","--lib"],"timeout":"5m"}`. A single command element is a shell line. Several elements are passed as arguments. Use `xt_ps` with `{"all":true}` to see finished jobs, then `xt_logs` with `{"run":"RUN_ID","placement":true}` for the placement decision. Attach to a detached session from an interactive terminal with `xt attach`.

For a development server, call `xt_session` with `{"target":"studio","command":["npm","run","dev"],"port":["8080:3000"],"ttl":"2h"}`. The target must advertise `cap:sessions` and `cap:ports`. Read the mappings with `xt_sessions` and pass the lease ID to `xt_release` when finished.

To let a trusted paired device take the keyboard, include `"share":["DEVICE_PUBLIC_KEY"]` in `xt_session`. For `xt_sessions`, pass `{"target":"studio"}` to list accessible live terminals directly on the worker. Omitting the target lists this client’s sessions.

A pending approval leaves the connection free for another call. A person can answer with `xt approve RUN_ID` or `xt approve RUN_ID --deny`. Cancellation of a pending tool request stops its CLI job. Closing stdin cancels in-flight calls. Completed lease and session requests keep their usual lifetimes.

The [stdio transport](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports) accepts newline-delimited JSON messages up to 1 MiB and eight active calls per connection. Each [tool result](https://modelcontextprotocol.io/specification/2025-11-25/server/tools) includes `exit`, `stdout`, `stderr`, `stdoutTruncated` and `stderrTruncated` in `structuredContent` and as JSON text. Output is UTF-8 with replacement, limited to the first 256 KiB of each stream. Check the truncation flags before parsing a record or report. Use `xt record` directly for large signed records.

## Using Crosstown with Amp

[Amp](https://ampcode.com) can use Crosstown in two ways. Its normal build and test commands can join your queue, and it can call the Crosstown tools to choose a machine or read results. Set up either one, or both. A person's build goes ahead of Amp's waiting ones, and the console marks Amp's jobs as agent work.

Jobs run on the targets you have connected. Amp's own cloud machines, its orbs and boxes, cannot be added as targets. An Amp thread running in an orb cannot see the queue on your computer.

### Queueing Amp's normal commands

Run `xt setup shims` in a terminal, then run the `export` command it prints. Start `amp` in that same terminal. See [Trying interception in one shell](#trying-interception-in-one-shell) for what the shims do.

To check it, ask Amp to run `xt shims status --json`. Its builds and tests join the queue when `path.on_path` is true. Run `xt ps --all` in another terminal to see them.

### Giving Amp the Crosstown tools

Add the [MCP server](#connecting-an-mcp-client) and the Crosstown skill:

~~~sh
amp mcp add crosstown --env 'XT_KEY=${XT_KEY}' -- xt mcp --require-agent
amp skill add --global crosstown-sh/crosstown/skills/crosstown
~~~

Keep the single quotes. They save the variable's name in Amp's settings instead of the key, and Amp fills it in when it starts the server. If you set `XT_CONFIG` or `XT_STATE_DIR`, pass each one with `--env` the same way.

Then issue Amp a [key of its own](#agents-and-spending-approvals) and start it with that key. This needs [device enrolment](docs/device-trust.md). The example allows Amp to use the target called `here` for eight hours:

~~~sh
amp_key=$(xt agent new amp --targets here --budget 5usd --expires 8h) && XT_KEY="$amp_key" amp
unset amp_key
~~~

Run `amp mcp doctor` in the same way, with `XT_KEY` set, to check that the server starts. To share the server with everyone on a project, add `--workspace` before the `--`. Each person then approves it once with `amp mcp approve crosstown`.

## Inspecting activity

Run `xt ui --demo` for a sample fleet. It uses no config, queue or credentials. Run `xt ui` for the current state directory. The console shows running and queued commands, reasons for waiting, callers sharing an execution, free slots and monthly ledger totals. Select a row for placement, resource measurements and the latest 64 KiB of any saved log. Remote readings come from the local cache.

The [workspace guide](docs/console.md) shows the desktop and phone layouts. Press `/` to search, filter by state or target and inspect placement alongside current capacity.

Use `xt ui --probes` for [Check target](docs/console.md#check-a-target). This private link allows software version checks, SSH connections to owned workers, helper installation and signed roster exchange. Open the review to check the destination before connecting.

Run `xt ui --pairing` on each computer to [create or join a signed roster](docs/device-trust.md#pair-in-the-browser). The **Check device** action can also sync a signed roster and [check an offered target](docs/device-trust.md#check-a-paired-device). Keep both links private. This gives the link holder device enrolment authority using your keychain.

Run `xt ui --onboard` to set up an empty workspace, add targets or [manage PATH shims](docs/console.md#turn-on-command-interception). The console supports this machine, paired workers, SSH hosts, selected SSH aliases, tailnet peers, CI services and external providers. Review changes before saving. **Use setup links only with trusted administrators.** Targets can specify programs that run under your account. Switching shims affects every shell using the same directory.

Open the private link printed in the terminal. Keep that link private because explicit commands and their logs may contain secrets. It works until you stop the server with Ctrl-C. The browser removes the token from the address bar and keeps it in memory. Reloading requires reopening the original link.

The live console starts read-only. Use the month controls to inspect spending by member, team, agent, target or provider. To allow decisions for this session, start `xt ui --approvals` in a member shell. Anyone with that link can approve or deny paid runs on your behalf. Open a pending request to review the command, target, account, maximum and any exceeded limits. A changed quote requires a fresh review. Demo sessions cannot authorise spending.

Use `xt ui --controls` to let the link holder pause new work on a target, resume it or request cancellation from a live run's owner. Holding a target lets running jobs finish. Resuming may start queued work immediately under the configured spending policy. The console checks that the hold still matches what you reviewed. Cancelling a joined caller only detaches that caller. Follow the run to its final status, as cleanup can take time. Use `xt cancel <run>` for recovery when the owner is gone. Add `--approvals` separately to enable spending decisions in the same session.

Run `xt ui --submit` in a project to enable **New work**. It can submit commands, reserve slots, run on a lease and start or attach to local and SSH terminals. **Anyone with that link can run commands as your user.** Only enable submission for trusted operators. The browser uses the launch directory and defaults to no paid overages. Requests keep running if the console closes. See [sending work to the local console](docs/local-submission.md) for terminal controls, API examples and recovery by request ID.

The [local API contract](docs/local-api.json) covers the real and demo servers. Each invocation binds to a loopback port and issues its own bearer token. Use the exact printed host and port. If an Origin header is present it must match that origin. Send the token after the fragment marker in the Authorization header using the Bearer scheme. `GET /v1/events` streams full snapshots every two seconds. `GET /v1/snapshot` returns one snapshot and `GET /v1/runs/{id}` returns a single run. Agent keys cannot open the live console.

## Trying interception in one shell

For a guided setup, use **Settings → Command interception → Set up shims** in [the setup console](docs/console.md#turn-on-command-interception). The CLI and browser share a switch. Only a shell with the shim directory ahead of a tool on PATH will intercept its commands.

Use the terminal where you put `xt` on PATH. The shims use the local target named `here`, or the only local target. Setup writes links under the state directory and prints a shell command. It leaves shell profiles alone.

In a Rust project, try the following in a subshell. It uses a temporary queue, so your existing settings stay in place. For another project, replace `cargo test` in both lines with your usual test command.

```sh
(
  trial=$(mktemp -d) || exit 1
  export XT_CONFIG="$trial/targets.toml" XT_STATE_DIR="$trial/state"
  xt add here --local --slots 2 || exit 1
  xt setup shims || exit 1
  export PATH="$XT_STATE_DIR/shims:$PATH"
  xt shims status --json
  xt classify cargo test
  cargo test
  xt ps --all
  xt shims off
  xt daemon stop
)
```

To use your regular queue, run `xt setup shims` in the terminal your agent will use. Review and run the printed `export` command there, then check `xt shims status`. Start the agent in that shell. Use `xt shims off` to bypass the queue for subsequent commands in all shells sharing this state directory.

The `enabled` field in `xt shims status --json` shows the switch for the whole directory. The `path` fields describe the calling process. Check `path.first` for commands with a working shim and a real executable behind it, `path.shadowed` for commands found earlier on PATH and `path.missing_tool` for links without an executable. All three lists are empty when `path.on_path` is false. Shell functions, aliases and cached paths can also change what a shell runs.

Quick commands such as `npm ci` pass through. A recognised test, build, check or browser command joins the same queue as `xt run`. By default it runs in the caller's directory with the original streams and arguments. Nested tools use the original PATH without the shims. Local interception skips target setup and environment overrides. By default the shim records placement and measurements and keeps arguments and tool output out of the log. If the gate is unavailable before it takes ownership, the shim warns and runs the tool directly. A gated call carrying an agent credential requires authorisation and fails closed if it cannot obtain it. It never retries a command after taking ownership. A missing executable returns 127.

To follow intercepted jobs in the dashboard and [search their output](#debugging-with-saved-output) later, open **Set up shims → Output capture**. Review the scope and choose **Save piped output**. A member can also review and save the setting from a terminal.

~~~sh
xt shims status --json
xt shims capture on
xt shims capture on --apply
~~~

This sets `save_output = true` under `[intercept]`. It applies to future intercepted commands in every shell using the configuration. Output can include credentials and arguments printed by the tool. Keep logs private. Set `XT_NO_LOG=1` for a sensitive invocation. Use `xt shims capture off --apply` to stop recording future commands. Existing logs, running jobs and the shim switch stay unchanged.

Capture applies to local and SSH jobs with standard input from `/dev/null` and both output streams piped, as in many agent runners. Terminal sessions, file redirection and pass-through commands keep their usual streams. The caller still receives stdout and stderr separately. The private log combines them and can be incomplete if storage fails. Shared commands save one copy. Select any joined caller in the dashboard or pass its ID to `xt logs`. Use `xt logs RUN --placement` to see which run it joined.

If there’s no output, check `shim_capture` in `xt ps --all --json`. The values `off`, `opted_out` and `incompatible_streams` explain why no log was requested. `requested` means the client tried to capture eligible output. Older records and explicit runs can have no value. Changing the setting cannot recover earlier output.

The first gated command starts the sibling `xtd` executable. It listens on a private Unix socket, checks peer credentials and exits after 30 idle minutes. `xt daemon status --json` reports its PID and queue counts. Stop refuses while clients are connected. For a foreground service use `xtd serve`, optionally with `--idle-seconds N`. Each tool has a separate supervisor. A daemon crash leaves admitted commands running with their slots held. A waiting or joined caller that loses its connection exits 125.

### Running a dedicated worker at boot

The [Linux worker preview](docs/installed-worker.md) uses a separate systemd account and an encrypted device credential. It connects out to a private relay, checks signed membership and accepts only approved offline VM jobs. Preview the unit on any machine with `xt setup xtd --worker --print`. The preview requires Linux x86-64 and KVM to run. Physical boot and isolation trials remain open.

For repeatable commands only, `xt run --retry-preempted` permits [one new attempt after confirmed VM handback](docs/installed-worker.md#retry-after-an-owner-reclaims-a-vm). Only another eligible offline VM with the same image and inputs can take it. The normal behaviour is to stop.

### Running the local queue at login

Use `xt setup xtd --print` to review the login definition. This reads the selected config and prints the service file without writing it. Use a stable installation with `xtd` alongside `xt`, a permanent local config and a permanent state directory. Keep both binaries and these directories under your control.

When you choose to install, run `xt setup xtd` as the account using the shims. If an on-demand queue is running, wait until it has no clients and use `xt daemon stop` first. Setup writes a [macOS LaunchAgent](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingLaunchdJobs.html) or a [systemd user service](https://man7.org/linux/man-pages/man5/systemd.service.5.html) and checks that the matching daemon responds. The file name includes a hash of the state path. An existing file must match the definition exactly. A manager failure can leave the file in place. Review the reported path before retrying.

`xt daemon status --json` reports `idle_seconds` of zero for a persistent queue. You can also run `xtd serve --persistent` in the foreground to try this mode. A deliberate idle stop allows the service to exit. The next intercepted command may start an on-demand queue. To resume the login service before the next login, run setup again with the queue stopped.

`xt setup xtd --uninstall` uses the same executable location, config and state paths. It asks the persistent queue to stop, refuses if clients remain, and removes the matching registration and service file. It keeps binaries, shims, configuration, keys, logs and history. This mode is only for your own commands in your login session. It has no network listener and cannot accept work from borrowers.

### Letting a busy machine send work over SSH

Worker overflow is off by default. Under **Settings → Command interception**, choose **Worker overflow → Choose overflow workers**. Select trusted workers, review which command classes can move and choose **Save overflow**. This sets the complete list. Adding a new connection later leaves that list unchanged.

From a terminal, replace `box` with a trusted SSH or paired worker with a matching native `xtd` and the tools your project needs. Check the destination and matching command classes before saving.

~~~sh
xt overflow
xt overflow --target box --after 30s
xt overflow --target box --after 30s --apply
xt overflow --json
~~~

Repeat `--target` for each allowed worker. Without timing history, `--after` sets the wait before considering movement. Leave it out to keep the configured wait, which defaults to 30 seconds. With timing history Crosstown compares finish times. To clear the list and keep intercepted commands here, use `xt overflow --off --apply`. Changing this policy leaves the shim switch alone and does not contact workers.

For additional rules, edit the existing `[intercept]` table. In this example, a build must return the specified file.

```toml
[intercept]
move = true
targets = ["box"]
move_after = "30s"
fetch = { build = ["target/release/my-program"] }
```

Optional `[intercept.needs]` entries apply [capability selectors](#matching-capability-tags) to offloading by class. For example, the following settings restrict browser suites to one browser version range and tests to machines in the west pool. A label on the provider applies to every target using it. Set narrower labels on individual machines.

```toml
[intercept.needs]
browser = ["browser>=126", "browser<130", "graphics=on"]
test = ["pool=west"]
```

A target with `tags = ["browser=127.1", "graphics=on"]` meets the browser requirements. Two versions outside the range cannot combine to meet it. The selectors can also require connector features or measured tools such as `tool:node@22`. CPU, memory and disk requests remain options for explicit runs. A mismatch excludes that destination and leaves local execution available.

A free local slot that meets the resource requirements wins immediately. If the machine is busy, xt compares the remaining expected wait and run time here with the time to prepare and run on the other machine. It uses the last five measured runs of this command per target. Without both estimates it waits `move_after` before probing. Omitting `targets` allows all owned SSH targets with `auto = true`. Use `XT_NO_MOVE=1` for commands that need to stay here.

Only Git and [Jujutsu](#using-jujutsu) workspaces with stdin from `/dev/null` and both output streams piped are eligible. A terminal, non-UTF-8 arguments, recognised snapshot updates, and absolute path arguments keep work local. A signed agent needs both the local and destination targets in its grant. By default a browser suite needs a `browser` tag on the target or its provider. The earlier target setting `browser = true` also supplies this tag. To opt into routing by installed software, set `browser = ["tool:browser", "browser>=130"]` under `[intercept.needs]`. This admits an otherwise eligible worker without a declared browser tag and checks every version bound against the same measured release. A provider label alone cannot pass this check. A build needs declared outputs. Commands that edit files through custom scripts or depend on caller-only environment variables may need `XT_NO_MOVE=1`.

The payload includes tracked edits and untracked, non-ignored files. Set `tree = "committed"` on the SSH target to refuse dirty trees. Untracked filenames that look like credentials prevent automatic movement. Review tracked files, target overlays, setup and environment settings before enabling this. The worker uses the target's own environment and configured variables. The shim filters secret-like names, agent credentials and local PATH from `pass_env`. A name check cannot detect every secret.

The remote worker checks out the snapshot, runs setup and checks for the tool. If preparation fails, the caller keeps its place in the local queue. Once xt authorises launch it never replays the command, even on a lost connection. Use `xt logs --placement <run>` to inspect the choice.

Output paths are relative to the command directory. Use exact files or a single `*` in the final component, such as `dist/*.js`. Only regular files come back. Each matching file replaces its local counterpart by rename. Choose dedicated output paths because existing files there can be overwritten. If the checkout changes owners or a required result is missing or unsafe, a successful command reports 125. A failing command keeps its own exit status.

### Sharing a running command

When another caller on the same local account submits an identical command, the daemon can replay the output so far, stream the rest and return the original exit code. Each caller gets a run ID. `xt logs --placement <id>` shows which run a caller joined. Cancelling a follower detaches just that caller. Only the original command takes a slot and records resource usage.

Sharing requires matching arguments, executable, working directory, class, environment and Git tree contents, including ignored and untracked files. The daemon keeps the comparison key and up to 8 MiB of replay data per command in memory. A late caller queues separately once replay fills. A slow follower may lose its stream and exit 125. Only commands with stdin from `/dev/null` and both outputs piped can share. Signed agents, terminals, recognised update flags, symlinks in the tree and workspaces that exceed the scan limits (64 MiB, 8,192 entries or 350 ms per scan) skip sharing. Set `XT_NO_MERGE=1` for commands with side effects or inputs outside the tree that must run once per invocation.

## Interrupted local runs

An explicit local run starts a supervisor from the same `xt` executable. A shim starts its supervisor from the sibling `xtd` executable. If the caller dies, the supervisor stops the command’s process group, even if no other work is queued. On Linux with a writable cgroup v2 delegation and `cgroup.kill`, the supervisor also puts the gated worker in its own cgroup before releasing it. This covers descendants that create a new process group. Elsewhere a process that deliberately leaves the group can outlive the run. The supervisor does not change system delegation or enable controllers.

The timeout includes Git preparation, credential commands, provider requests and execution. Time waiting in the local slot queue is excluded. Stopping and confirming cleanup have separate time limits. A file transfer that runs out of time can leave partial output.

For native SSH runs, `xt` uploads `xtd` under its SHA-256 hash in the host's work directory. A run keeps its original helper version for cancellation and status checks. Do not remove old helpers while runs still refer to them. The host supervisor locks the slot before checkout. If the connection disappears, the supervisor allows ten seconds for cleanup requests before stopping the process group itself. Use `xt cancel <run>` to retry unconfirmed cleanup once the original host is reachable.

Local and native SSH runs record CPU time in microseconds and peak memory in bytes in `runs/<run>/usage.json` under the client's state directory. The receipt names the containment method and measurement sources. A Linux cgroup can supply the whole group's `memory.peak` and `cpu.stat`. The fallback is the largest child RSS reported by the OS. Concurrent children can use more memory together. A probe reads the machine's current load, CPU count, free disk, memory and pressure where available. Probing an SSH target does not start a rented machine.

`xt ps` shows a run as `orphaned` if the caller disappeared before recording a result. The next request for its slot checks cleanup, or you can run `xt cancel <run>` to check immediately. If the only evidence is a saved process group number, the slot stays busy until that group is gone. A number can be reused, so recovery never sends a stop signal based on that number alone.

## Unconfirmed CI charges

If GitHub Actions or CircleCI loses a reply, a job may still have started. An acknowledged cancellation can also take time to finish. In either case, `xt` reserves the slot and the job’s full limit at the original rate until it can verify the outcome. The reservation survives a restart and does not expire when the local timeout passes. A command whose exit code is already known still returns that code.

Use `xt usage` to see pending charges, then `xt reconcile` to check all pending runs or `xt reconcile <run>` to check one. A caller waiting for a slot also retries recovery. These checks never resubmit a job or request cancellation. Use `xt cancel <run>` if you also want to stop the job. Recovery needs the original CI destination and credentials with access to it.

Once the job is accounted for, the slot stays reserved until `xt` can confirm its scratch branch is gone. If deletion fails, restore push access and retry reconciliation. Use `xt sweep <target>` to retry recovery and list remaining scratch branches. It leaves active runs, unrecorded branches and branches moved to a different commit alone. Inspect those branches with the repository owner before removing anything manually. Both `reconcile` and `sweep` exit 1 if anything they checked remains unresolved.

Once the provider reports final timing, `xt` replaces the reservation with the job’s rounded minutes in the month the slot was claimed. A started job counts for at least one minute at the configured rate. A pipeline rejected before it ran a job costs zero. Repeated checks do not add another charge.

## Build on one runner, test on another

On a github target, `--keep <path>` leaves files the command made (relative to its directory; globs allowed) in the runs repository as an artifact for a day, without copying them back. A later run on a github target of the same runs repository starts with them in the same places with `--input <run>`, on the tree that run was sent (`--ref` names another), so tests run against the files they were built from even if the working tree changed meanwhile. Its workflow fetches them in a step of its own, with the job's own token (`actions: read`), so the command never sees a token. Files are kept only when the command succeeds. For example, build a test archive on a big runner and run it on a small one:

```sh
xt run -t bs --keep tests.tar.zst -- cargo nextest archive --archive-file tests.tar.zst
xt run -t bs4 --input <that run> -- cargo nextest run --archive-file tests.tar.zst --workspace-remap .
```

The artifact is uploaded uncompressed (an archive is compressed already) and counts against the account's Actions storage while it lasts. CircleCI targets refuse `--keep` and `--input`.

## A machine you rent: Oracle Cloud

An `oracle` target is an instance that already exists in your Oracle Cloud account. xt never creates or deletes one. It starts the instance for a run, and the instance's own watchdog stops it when nothing holds it. Once it is up, it behaves as an ssh target.

```toml
[targets.vm]
kind = "oracle"
instance = "ocid1.instance.oc1.eu-frankfurt-1.…"
region = "eu-frankfurt-1"
tenancy = "ocid1.tenancy.oc1..…"
user = "ocid1.user.oc1..…"          # allowed to read, start, stop and resize it, plus usage for allowance checks
fingerprint = "85:e2:…"
key_command = "…prints the API key…"   # or key_env (default OCI_API_KEY)
shapes = [{ ocpus = 16, memory_gbs = 32 }, { ocpus = 8, memory_gbs = 16 }]
core_hour = 0.007987                # list prices
gb_hour = 0.00119805
budget = 38.0                       # a month, never passed
currency = "GBP"
lease = "sudo -n /usr/local/sbin/ci-lease"
host = "ci@100.64.0.5"              # then everything an ssh target takes
identity = "~/.ssh/vm_ed25519"
work_dir = "/home/ci/xt"
```

**Starting a run.**
- A stopped instance is set to the first size in `shapes`, but only if it isn't at that size already, then started.
- If Oracle has no room for that size, the next size is tried.
- While the instance is still changing after a resize, Oracle answers `409`. xt tries again for up to 10 minutes, and never counts that as a refusal.
- Every refusal is recorded in `machines/<target>-refusals.jsonl` in xt's state dir.
- If no size has room, the run exits 69, and the target is held for 15 minutes, so runs go elsewhere.
- A run that needs memory says so: `--min-memory-gb 32`. It starts the instance only at a size with that much, and won't take it running at a smaller one, which it leaves as it is. If the size it needs has no room, or the instance is running smaller, the run exits 69, but the target isn't held, because the smaller size may still do for other runs. A run whose floor no size in `shapes` meets is refused at once (exit 125), as is one on a target that isn't `oracle`.

**The lease.**
- Once ssh answers, xt takes the instance's lease for the run (`<lease> take <run> <seconds>`).
- It renews the lease every minute (`lease_ttl`, default 5m) and releases it with a linger (`linger`, default 10m), so the next run finds the instance warm.
- The instance must stop itself through Oracle's API when its lease lapses. Shutting down the OS doesn't stop Oracle's billing.
- If xt can't reach the instance for longer than the lease lasts, it stops the instance through the API.
- A run may hold the instance for at most `max_job_minutes` (default 240).
- If the instance's watchdog also stops it after so long up, whatever the lease, set `uptime_max` to that ceiling (`"12h"`). A run that finds the instance running checks how long it has been up (`/proc/uptime`). If the run's timeout, or `max_job_minutes`, wouldn't end before the ceiling, xt restarts the instance first, holding its lease through the stop.

**What it costs.**
- Oracle bills from start to stop, so xt counts sessions, not runs, at `core_hour` and `gb_hour` times the size.
- A session still open counts at the latest it can still be running.
- `xt usage` and `xt doctor` close sessions whose instance is stopped. They also stop an instance still running past its session's end.
- A run that could take the month past `budget` is refused before anything starts, whatever `--paid` says. Its need is its timeout (or `max_job_minutes`), plus 3 minutes to start, the linger, and 90 seconds to stop, at the largest size's price.
- `xt left` and `xt usage` show the target in money.
- The ledger also keeps core-seconds and GB-seconds. [Monthly compute allowances](docs/oracle-allowances.md) can deduct those resources separately across one tenancy. Unconfigured targets continue at list price.

Like a provider's runner, it takes committed work unless `--dirty` says otherwise, and it never takes a file that looks like a secret. Each request to Oracle is signed with the API key (HTTP signature v1, rsa-sha256), and the private key stays on the client. The configured compute API receives the signature. Enabling allowance reconciliation also signs requests to `usageapi.<region>.oci.oraclecloud.com`.

## How a target stays warm

xt sends the tree as a commit with no parent, made without touching your index or branches, so a push carries only file contents the other side lacks.

On an ssh target, each slot has one checkout that every caller shares, moved to the new commit with `git checkout`. Only files that changed get a new modification time, so cargo, make and the like rebuild only what changed. That holds even when the last run in that slot was someone else's branch.

A GitHub target keeps a directory, `{cache_dir}`, between runs with `actions/cache` (`cache = "actions"`) or a Blacksmith sticky disk (`cache = "sticky"`). Point your build output there with `env`.

## Setting up GitHub

Follow the [GitHub App guide](docs/github-app.md) to run Actions in the project's own private repository. Configure the App once on a provider. Each target selects its own repository and runner. Use `--need cap:project_repository` when only project-bound targets should qualify. The console and `xt targets` show which project each one accepts.

From the matching checkout, `xt setup github --target gh` checks the App identity and prints the installation link. Add `--install` to open the link. Choose the project on GitHub, then use `--write` separately to create the workflow locally. Review it before committing. Run `xt doctor` after upgrades.

Project runs push a snapshot to `xt/<run>`, exclude workflow definitions and check out the exact commit. Once the job ends or `xt` knows it never started, cleanup deletes the ref only if it still points to that commit. No shared base branch is created for App runs.

Existing token configurations still work, including private runs repositories. Keep those targets on providers without a `github_app` table. Plain `xt setup github` continues to print the workflow for manual review.

## Setting up CircleCI

1. Connect the runs repository to CircleCI.
2. Commit the output of `xt setup circleci` there as `.circleci/xt.yml`.
3. Add a pipeline definition that takes its config from `.circleci/xt.yml` on `main`, and put its id in the target's `definition_id`.
4. Run `xt login circleci`, and give the target the `token_command` it prints.

## Setup scripts

A target's `setup` runs in the tree before the command, for example to start the services the tests need. It can hand variables to the command by appending shell assignments to `$XT_ENV`:

```sh
printf 'DATABASE_URL=%q\n' "postgres://localhost:5432/app" >> "$XT_ENV"
```

`overlay = { ".xt/setup.sh" = "~/ci/setup.sh" }` adds a file from your machine to the tree it sends, for a script that isn't part of the project.

## Licence

Crosstown is licensed under either of

- the [Apache License, Version 2.0](LICENSE-APACHE), or
- the [MIT licence](LICENSE-MIT),

at your option. Packaged releases include both texts and the licences of the software they bundle.
