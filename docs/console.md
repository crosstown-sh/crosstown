# The local workspace

![Crosstown showing running and queued work alongside target capacity](images/workspace.png)

Run `xt ui --demo` to explore a sample queue without reading local state. Run `xt ui` to inspect your own work. Open the private loopback link printed in the terminal. Ctrl-C closes the console and invalidates the link. The tab keeps the link's key in its session storage, so a reload stays signed in. A new tab or another browser needs the link again. Each run of `xt ui` has a new port and key.

When the page cannot work it replaces the workspace with a full-page notice that says what to do next:

- **Open the workspace from its private link** means the tab has no key or the console refused it. From the desktop menu, choose **Open workspace…**. From a terminal, open the link printed by `xt ui`. The page forgets a refused key.
- **This console has ended** appears after several connection attempts fail. Its terminal closed, Ctrl-C was pressed, the desktop app quit or updated, or the admin session ended. Start a new console. **Try again** checks once more. A single dropped connection only shows **Reconnecting** beside the name.
- **The configuration can't be read** shows the file name, line, column and reason, without the file's contents. Fix the file and the workspace returns by itself. Run `xt ui` in a terminal to see the full error with the offending line.

Each console opens with only the powers its link grants. An action this console lacks stays in place, greyed out, with one line saying how to get it: the [desktop menu](tray.md) item to choose, or the `xt ui` flag to run. For example, **+ Add target** in a view-only workspace says to choose **Connections…** or run `xt ui --connections`.

| To | Desktop menu | Terminal |
|---|---|---|
| Add targets | **Connections…** | `xt ui --connections` or `xt ui --onboard` |
| Test, edit or disconnect connections | **Connections…** | `xt ui --connections` |
| Set up PATH shims and overflow | **Workspace setup and shims…** | `xt ui --onboard` |
| Check targets | **Check targets…** | `xt ui --probes` |
| Refresh usage | **Refresh billing…** | `xt ui --billing` |
| Start the queue at login | **Local queue at login…** | `xt ui --login-queue` |
| Approve spending | The spending notification | `xt ui --approvals` |
| Hold, resume or cancel | | `xt ui --controls` |
| Run commands | | `xt ui --submit` |
| Pair devices | | `xt ui --pairing` |

The sidebar groups its panels under **Targets**, **Spending**, **Devices** and **Settings**. A section with nothing to show leaves the list. The left arrow and right arrow keys move between sections.

A hidden tab closes its live connections after five seconds and reconnects when shown again. Output resumes from where it stopped. This keeps background tabs from using the browser's few connections per console.

The [desktop menu](tray.md) opens the same workspace. Its run links use a private fragment of the form `#TOKEN/RUN_ID`. The page removes the fragment from the address bar and opens the matching run if present. A link never submits a decision.

When a tenancy has [compute allowances](oracle-allowances.md), **Oracle compute** shows the current UTC month in its configured currency. Compare list cost, estimated charge, pending reservations and remaining budget. Each pool lists free CPU and memory use separately and the amount outside Crosstown. The reading comes from local state. A stale or incomplete reading switches the estimate to list price. Selecting a previous month under **Spending** changes only that panel.

## Connections

Connections is the one place to add a target. Choose [Connections](connections.md) in the navigation, **+ Add target** under **Targets**, or **Add this computer** on a new workspace. The library opens in the main column. The header, navigation and sidebar stay in place, and your targets stay under **Targets**, each card showing its service, placement, last connection test and actions. The tray opens the same view with `#TOKEN/connections`. Run `xt ui --connections` to answer requests, find private repositories, test a target and [edit or disconnect](connections.md#edit-or-disconnect) catalogue connections. A verified test shows its time and scope. A configured target may still need credentials or a worker check.

Besides the catalogue, **Find SSH hosts** under **Machines** checks the hosts in `~/.ssh/config` and adds the ones you choose. The **Advanced** filter has **Paired worker** and **Target TOML**. See [Add targets](#add-targets).

The **Tailscale** card [finds the machines on your tailnet](connections.md#find-machines-on-your-tailnet). It checks each one with your SSH login, suggests a name, slots and tags, and adds the ones you choose in one review. On a new workspace, the first-run card lists the machines it found beside **Add this computer**, with machines tagged `tag:crosstown` already selected. **Check and add** opens the same list. Listing them never connects. Once you have targets, the activity view and Connections show **N new machines on your tailnet →** when the tailnet has machines that aren't targets. The workspace reads the tailnet at most every five minutes and never connects in the background. The tray opens the list with `#TOKEN/tailnet`.

On an SSH card, [choose a listed device](connections.md#ssh-and-tailnet-devices) and use **Detect platform** to check the remote platform and local worker before saving. To add one tailnet device by name, choose **Enter a tailnet name instead** on the Tailscale card. Detection requires a trusted SSH host key.

For a GitHub Actions target saved through the library, open [Runner setup](connections.md#choose-a-runner) to verify a project App or download the workflow. Compare the workflow with the selected branch before testing the connection.

For a manual usage refresh, open `xt ui --billing`. Under **Targets**, choose **Refresh usage** on the target and check the pool, account fingerprint, month and destination. This separate link can read the configured bill and run credential helpers. Each review authorises one attempt. A stale review must be reopened. Targets on hold stay on hold. If the provider cannot supply a current reading the conservative estimate remains in force. Browsing Connections alone never triggers a refresh.

## Reservations

A [foreground lease](../README.md#tie-a-lease-to-a-running-client) depends on its original client. The time shown is the remaining idle or hard limit. Losing the client can end it sooner. In a console with submissions enabled, **Run here** uses an available lease. A slot labelled **Reserved for xt watch** belongs to its watcher between runs. **Release slot** stops any active command and ends the reservation.

## Find a run

Press `/` to search by command, workspace, run ID, target, lease, placement reason, agent name or public key. Narrow the list by state or select a target in the sidebar. Select the same target again to clear it. On a phone, use the target menu. The counters above the list describe the whole workspace. The sidebar counts reflect your search, caller and machine filters. Work without an assigned target appears under **All targets**.

Choose **Failed** to see nonzero exits, timeouts, refusals, unavailable workers and other recorded failures. This uses the recorded result, so a successful retry that printed an error stays out of the list. **Finished** includes cancellations, superseded runs and preemptions. With **Auto** on, the output pane follows the newest visible failure. Select a row to pin it. A failed run may have no output if it was refused before launch or capture was off.

For the same filter in a terminal, use `xt logs --recent 3 --failed -n 40`. The CLI filters before counting the last three runs and prints up to 40 lines per log. The dashboard filters the history already loaded.

Choose **Search logs** above the runs to [find a failure across jobs](images/workspace-log-search.png). Filter by caller, target, state or command first, then enter a literal phrase and press Enter. Each matching log appears once with its first hit highlighted. Select the hit to open the full log at that byte. Live output continues while you search. **Stop** ends the search and keeps the results so far.

A search uses the filtered list when you start, including up to 100 finished runs. It reads each log up to the size seen on its first page. A caller reusing another run shares its log. Jobs without readable output count as unavailable. Search again to include new output. Changing filters clears the results. Escape in the log search box restores the run list.

Use **All callers** to follow one agent across targets. Each signed grant has its own entry with a name and the start of its public key. Selecting it matches the full key, including when a name is reused. **Unidentified agent** groups runs marked as agent activity without a signed identity. **Other callers** covers the remaining runs. The menu appears when there is agent activity in the snapshot.

## Watch output

The [output pane](images/live-output.png) follows a running command while the list, counters and targets stay visible. With **Auto** on, it stays on the current job until that job ends and another matching one is running. Select a row to pin that job. Use **Auto** to follow the queue again. Select **Details** for the [placement decision, resource usage and record](images/workspace-detail.png), including any enabled controls. A spending review still opens its confirmation separately.

In **Details**, **Target selection** shows which target won and why Crosstown skipped other candidates. **Placement checks** shows what a waiting job needs. During a [spending review](images/placement-review.png), compare the proposed target and its maximum demand with the available allowance. A busy or held worker can become available while you decide. Approval triggers a fresh comparison. Expand **Placement details** for the full readings used in the comparison.

Scroll back or choose **Pause** to hold your place while new bytes arrive. **Jump to latest** resumes following. **Find** searches the displayed text, starting at the last match. Press Enter or Shift+Enter to move between matches and Escape to close search. Expand the pane for a longer trace. Closing the pane leaves the job running.

To look further back, enter a phrase in **Find** and choose **Full log**. Each result shows the byte offset and nearby lines. Use the arrows or Enter and Shift+Enter to move between pages of up to 24 matches. The search reads the saved bytes, ignoring ASCII letter case. Colour codes in the original stream can interrupt a phrase. Editing the query returns to recent output. Choose **Full log** again to search the new phrase.

Full searches stop at the size of the log when the search started. Streaming continues behind the results. Choose **Jump to latest** to resume. To reproduce a match in a terminal, use `xt logs RUN --from OFFSET` with the run ID and byte offset, omitting grouping commas.

The pane starts with the last 64 KiB and keeps roughly 65,536 characters. The stream reads the local log four times a second. Provider buffering can delay output. [Search across runs](../README.md#debugging-with-saved-output) with `xt logs`. [Intercepted commands](../README.md#trying-interception-in-one-shell) save no output by default. With capture enabled, the pane follows eligible piped commands. **Auto** prefers a running command with potential output over one known to have no log. Select a row to pin it. When capture was off, **Output capture** opens settings from a setup console. The pane also explains per-command opt-outs and incompatible streams. Selecting a caller marked **Reusing** shows the original run’s output and searches that log. The details still refer to the selected caller. Run output can contain sensitive information. Keep the private link and screenshots private.

## Read the target panel

The target panel shows free slots and reported software. Light segments mark busy slots. After a probe, **Draining** means the [worker is finishing registered work](worker-queue.md#drain-a-worker-for-maintenance) and refuses new tickets. Outlined slots are closed. **Waiting** shows that an [owner setting](../README.md#waiting-for-mains-power-or-an-idle-console) is keeping the slot closed until the configured UTC hours, idle time or mains power requirements are met. Check the reason below the slots. **Devices** reports [signed membership](device-trust.md). With `xt ui --pairing`, choose [Check device](device-trust.md#check-a-paired-device) to sync with a paired machine and read its available capacity. **Spending** lets you inspect earlier months and change how charges are grouped.

For [warm pools](warm-pools.md), the target preview shows the requested size and UTC window. The target card separates ready machines from active reservations and cold slots. An active reservation can be starting, serving a command or awaiting confirmation of cleanup. The spending panel shows the share of billed and reserved minutes used by pools. Opening the console starts no rentals.

Choose **Providers** for the current month to see [shared allowance estimates](../README.md#reconciling-a-provider-allowance). Each configured pool shows its local usage, the provider's reading for runs repositories, outside usage and minutes reserved for unfinished work. The higher of the two runs totals counts against the allowance. The dollar amount above it remains the local spend. Use `xt usage --refresh TARGET` in a terminal to update the selected account without settling instances or lifting a hold. Opening this panel reads only local state.

**Oracle compute** shows a fallback estimate at list price when a complete current reading is unavailable. For [Oracle allowances](oracle-allowances.md), use the displayed refresh command in the same workspace and watch for **Oracle usage + local records**. If a complete reading still cannot be established, Crosstown keeps the fallback and gives no free credit.

[Phone layout](images/workspace-phone.png) · [Adding a provider](images/provider-setup.png) · [Paired worker setup](images/paired-worker.png) · [Phone review](images/paired-worker-phone.png)

## Run a command or start a terminal

Run `xt ui --submit` from the project directory to enable [**New work**](local-submission.md#in-the-browser). Anyone with the link can run commands as you. Keep it private. The workspace opened by the desktop menu starts read-only.

Choose [**No source transfer**](../README.md#running-without-source-transfer) for work that uses tools or data already on a machine. A local command stays in the directory shown. A remote command uses a separate directory on the worker. The lease card and run details show this choice.

Choose [**Selected files**](images/selected-files.png) under **Source** to send only the [paths you name](../README.md#running-with-selected-files). The form starts with owned machines only. The run detail shows the file count and total input size.

Select **Start a terminal session** and choose an owned worker. For a development server on port 3000, enter `npm run dev` and [forward 8080:3000](images/session-ports.png). Visit `http://127.0.0.1:8080` on the computer running the console. The field appears only for workers with session and port support. On a direct worker, leave **Terminal access** private or [invite another trusted computer](direct-worker.md#share-a-terminal-with-another-device) at launch. Select [**Attach**](images/mobile-terminal.png) on the lease card to type. Detaching keeps the program and forwarded ports open. Select **End session** to stop both.

When you reattach, wait for **Connected** before typing. The same tab can resume from the last clean detach. A fresh page [rebuilds the screen](local-submission.md#attaching-a-terminal) from the log, so the first connection to a long-running session can take longer. If the connection drops while sending input, check the screen before repeating it.

## Inspect a target

**Availability unknown** means Crosstown cannot confirm any free slots. For an owned worker, the last capacity check must be at most 30 seconds old. A remote slot held by another client counts as busy. Local locks still count even if the worker last reported free slots. Opening the dashboard never connects to the worker.

A failed check leaves a dated reason on the card and removes its slots from the free total. **xtd unavailable** means Crosstown could not use a native helper. Check the [SSH worker builds](updates.md#check-a-fleet-before-switching) with `xt doctor --ssh`. **Worker unreachable** records a connection failure. **Worker check failed** covers other errors, including a failed platform check. The card omits raw errors, SSH output and local helper paths.

Use **Check target** in a checks session or `xt targets --probe NAME` in a terminal when it is safe to contact the worker. The next successful capacity check clears the warning. Older software observations keep their dates. The warning does not block placement or schedule retries.

For a configured [provider login](provider-login.md#desktop-review), choose **Sign in** to review the authorization and token destinations and permissions. **Check sign-in** checks local storage and the known expiry. A custom helper requires shell access as well as setup access. Opening a card never reads credentials.

A [GitHub App target](github-app.md) shows its project under the slot bar. Match it to the checkout's origin before submitting work. The project name comes from configuration. Opening the card does not authenticate to GitHub or inspect the repository.

**Provider secrets** lists the names the target allows. **Every run** identifies the defaults. When you have submission access, choose an executor in **New work** to [select optional secrets](images/provider-secrets-phone.png). Only the selected names and defaults reach the job adapter. Read the [provider requirements](external-executors.md#provider-secrets) before giving a target access.

**Minimum runtime** shows the minimum isolation requested by this client. After a successful probe, the card also shows any [worker requirement](worker-queue.md#require-a-runtime-on-the-worker) above host level. When the two agree, [**Client and worker minimum**](images/worker-runtime.png) shows their shared requirement. Expand **Capabilities** for the actual runtime. **Outbound hosts** shows the [job's network policy](external-executors.md#outbound-network-policy) when configured. **None** requests no outbound connections. A missing line leaves the choice to the provider. The card shows local requirements. Enforcement still depends on the provider.

**Included minutes only** means the provider or connector disallows spending beyond the local allowance. An explicit target selection cannot override it. See [included minutes only](../README.md#included-minutes-only).

A machine with [Wake-on-LAN](../README.md#waking-an-owned-worker) enabled shows the sender and how long Crosstown will wait for it to answer. A striped slot has no current reading. Checking a target from the console never sends a wake packet. A submitted command can request one. Open its placement record to see when it asked and how long the worker took to respond.

An [offline VM](virtual-machines.md) shows the selected disk digest, CPU count, memory and disposable disk size. Until a recent check confirms the host can open KVM and the image, its slots show **Availability unknown**. A check starts no guest. The host verifies the full digest while making a copy at launch.

A machine card shows a [startup estimate](../README.md#choosing-between-available-targets) when one is available. It comes from the provider or target configuration, or recent completed runs. The estimate excludes time waiting for a slot. For a billed target, check the minimum period on the card and again when reviewing a spending request. The review binds that minimum to the quoted amount.

Expand **Capabilities** under a target to see [where its labels came from](images/capabilities.png). **Provider tags** are shared across the provider's targets. **Target tags** apply to that machine or image. **Platform** shows the machine details used in routing. **Features** lists the trust level, runtime and supported features. A label with a similar name cannot grant one of those features.

For a [signed worker](worker-queue.md#require-signed-launches), **Signed launches** compares the configured worker key with this computer’s signed list of devices, its roster. A match reads **Worker is on this computer’s signed list** with the list’s revision. Amber text means the key isn’t on the list or the list can’t be read. Expand **Capabilities** to compare the full public key with the worker's `xt device status`. When the local roster cannot be verified the workspace hides the key. **Worker had list revision N at its last check** shows the worker’s roster revision. If it differs from this device’s revision, the line turns amber. Use `xt targets --probe NAME` as a member for a fresh [roster sync](worker-queue.md#automatic-roster-sync). The worker checks its own policy and roster separately at launch.

[Signed worker on desktop](images/signed-worker.png) · [Signed worker on a phone](images/signed-worker-phone.png)

**Measured** shows the latest observations and their age. Expand **Software** for the full report or **Checked tools** for a partial check. For example, a declared `browser=155` and a measured `browser=124` can coexist. [Require `tool:browser`](../README.md#choosing-a-machine-by-software) alongside `browser>=150` to exclude that target until the installed version changes. Opening the panel never contacts a provider or starts a probe. On a [phone](images/capabilities-phone.png), scroll past the queue to find the same controls.

Expand [**Traffic**](images/worker-traffic-phone.png) on a paired machine to compare [direct and relay connections](direct-worker.md#read-worker-traffic) for the current UTC month. **Relay only** means this client recorded all its traffic to that worker through the relay. Select **Targets** in the spending panel to compare earlier months by target name, including any previous worker under that name. Viewing the counters uses local data.

For a [shared worker](worker-queue.md#reading-a-shared-queue), amber segments show offers awaiting handoff. The waiting count includes other computers. Stripes mean there is no recent worker reading. Use `xt targets --probe NAME` to update it.

## Check a target

Run `xt ui --probes` or choose **Check targets** from the [desktop menu](tray.md). Keep this link private. It lets the holder run version checks on owned machines, inspect configured local container engines and KVM access, and use configured SSH or direct worker access. The menu opens a separate session that ends after ten minutes without use.

1. Choose **Check target** under an owned computer. The action is unavailable for rentals and CI jobs. In other consoles the button is greyed out and the line under the targets names this menu item.
2. Review the [destination and worker directory](images/check-target.png). On SSH targets Crosstown may install its helper there. On a paired worker it uses pinned TLS. For a [private relay](direct-worker.md#use-a-private-relay), check both the relay address and the 8 MiB archive limit. For signed workers, compare the [public key](images/check-target-phone.png) with the worker’s `xt device status`. A check can prompt for your keychain and transfer the newer signed roster in either direction.
3. Confirm to update capacity and software. For local or worker containers the check reads capacity and the image cache. It never pulls an image. This creates no checkout, job or lease. Check again if the configuration or local signed roster changed. When another check is in progress, wait for its reading.

Machines that offer [tools on demand](toolchains.md) show those versions under **Available on demand** in their software details. Checking a target runs any [installed probes approved by its owner](toolchains.md#register-another-tool) and lists their versions under **Measured**. It reads package offers without fetching them. An explicit job can stage a package when its tool requirements call for one.

A failed worker check clears its recent capacity and roster reading. The last successful software report remains visible with its age. Closing the dialog leaves a submitted check in progress. Even if inventory fails, a roster change may have reached the other device. Check the two revisions before trying again. For diagnostics use `xt targets --probe NAME`.

## Start with a separate configuration

Use your own trial directory when other clients are active. These commands leave installed binaries, shell profiles and existing configuration alone. Run them from the checkout.

~~~sh
(
  cargo build --locked --release -j 1 --target-dir target/standalone-check --bins || exit 1
  trial=$(mktemp -d) || exit 1
  export XT_STATE_DIR="$trial/state" XT_CONFIG="$trial/targets.toml"
  target/standalone-check/release/xt ui --onboard
)
~~~

**Keep setup links private.** A holder can read host names, manage PATH shims, start provider sign-in and write persistent target settings. These can include programs that later run as your user or send work to another machine. Grant this access only to a trusted administrator. Closing the console leaves saved targets in place. Reopen with `xt ui` for read-only access. Other opt-ins include `--controls` for target holds and cancellation, `--approvals` for spending decisions and [`--submit` for shell access](local-submission.md).

## Turn on command interception

After adding this machine, open **Settings → Command interception → Set up shims**. The [desktop review](images/shim-review.png) shows the local target, permitted workers, config and shim directory. With movement enabled, expand [**Where commands can run**](images/shim-routes.png) to check each class's destinations, requirements and reasons a target was excluded. For example, a build stays local until it has declared outputs. These are configuration checks. No target is contacted, and actual dispatch still depends on the caller, project, measured tools and free capacity. See the [phone layout](images/shim-routes-phone.png). Expand the tool list to check which links will be added. If several local targets exist, name one `here`. A missing local target prevents installation and activation. You can still turn off an existing installation.

1. Check the worker destinations. A recognised command may send source to one of them when local capacity is tight. For a local-only trial keep `intercept.move` off, its default.
2. Choose **Install and turn on**. This creates links under the state directory. Crosstown leaves your shell profiles alone. **Turn off** and **Turn on** apply to future commands in every shell using those links. Running work keeps its slot. If an existing directory belongs to a different `xt` executable, use that installation or a separate state directory.
3. In the [enabled view](images/shim-phone.png), copy the exports into a fresh Bash or Zsh shell on the same machine. They select this workspace's config and state and put these shims first on PATH. Use the same `xt` build for diagnostics. The exports do not install a new `xt` command.
4. Run `xt shims status --json` in that shell. Look for the tool in `path.first` and check that `enabled` is true. A directory on the console's PATH only describes the process that started the console. Other shells and agents can have different paths. Run a test and check the queue. Close the trial shell to discard its environment.

### Save piped output

In **PATH shims**, expand **Output capture** and read the [scope of the change](images/capture-review-phone.png). **Save piped output** applies to future intercepted commands using this configuration across all shells. Standard input must be `/dev/null` and both output streams must be pipes. Logs can include secrets. **Stop saving output** leaves existing logs in place. Neither action installs or enables shims. From a terminal use `xt shims capture on` to review the change and add `--apply` to save it.

### Choose overflow workers

Open **Settings → Command interception** and choose **Worker overflow** or **Set up shims**. Select **Choose overflow workers** when this computer and an eligible owned worker are configured. Select the complete list of trusted destinations. The editor excludes paid targets, workers using a guest runtime and targets that require named secrets. Review any custom SSH transport, setup, overlays and allowed environment variables. Eligible jobs can carry local edits and untracked files unless the worker requires a committed tree.

Set the wait for commands without timing history, then choose **Preview**. Check each [class and destination](images/overflow-review-phone.png). Choose **Save overflow** to replace the movement policy for this configuration. A fixed list excludes future workers until you select them. To switch back, clear every selection, review and choose **Keep work local**. This leaves the PATH switch, running jobs, output rules and capability requirements in place.

The [terminal equivalent](../README.md#letting-a-busy-machine-send-work-over-ssh) is `xt overflow`. The browser uses `overflow-preview` and `overflow-apply` with separate session-bound revisions. A changed host, delay, selection, configuration or shim switch invalidates the review. If a write is unconfirmed, open the settings again.

Expand **Start the local queue at login** to preview the service for the selected config and state. Running the preview prints the [login definition](../README.md#running-the-local-queue-at-login) without installing it. The option requires a local target and an `xtd` beside the console executable.

The [API](local-api.json) returns a session-specific revision with each review. It checks the reviewed configuration, link set, switch and PATH again before applying a change. If an edit intervenes or the reply is lost, reopen the review to check the current state. Installation adds missing links and leaves previous links in place. A removed custom command passes through when the config no longer lists it.

## Start the queue at login

Choose **Local queue at login…** from the tray or open `xt ui --login-queue`. The console opens on **Settings**; choose **Set up login queue**. This private link can register and remove a service for your account on this computer. Keep it separate from read-only, setup and other admin links. It has no system worker or lending controls.

Check the paths, expand **Service definition** and make sure the app, target configuration and state are in permanent locations. Choose **Start at login** to install and start the queue. If an existing registration matches but is stopped, **Start now** reuses it. When an on-demand queue is running, wait for it to become idle before running `xt daemon stop` in that workspace.

**Remove from login** stops only an idle queue and removes the matching service. Settings, shims and run history stay in place. An unexpected service file blocks changes. If a request times out, choose **Check again** before retrying. A manager failure can leave the file on disk. Compare it with `xt setup xtd --print` and check the [login service guide](../README.md#running-the-local-queue-at-login).

## Pair devices

Open a separate `xt ui --pairing` session to enable [creating or joining a roster](device-trust.md#pair-in-the-browser). The admin and joining computer each use their own local browser. Keep the links private. Device trust and machine configuration have independent controls. Pairing a computer does not yet configure an SSH target.

## Add targets

1. Open Connections with **+ Add target**, the navigation or the tray’s **Connections…**. Adding needs `xt ui --connections` or `xt ui --onboard`. Both work when the config does not exist yet. On a new workspace, **Add this computer** opens the **This computer** form directly.
2. Choose a card. Start with **This computer** and a small slot count. Use one local target so the scheduler counts your machine’s capacity once.
3. Enter optional target tags separated by commas, for example `render, sdk=16.10`. Placement requirements such as `sdk>=16` belong on the command. A tag cannot grant permissions.
4. Choose **Preview** and check the destination file, host, slots, placement and effective tags. Choose **Edit** to change the settings or **Save** to apply them. The existing queue and currently running processes stay in place. The new target appears under **Targets**.

| Card | What to supply |
|---|---|
| This computer | A unique target name. Set [UTC hours, idle time or mains power](../README.md#waiting-for-mains-power-or-an-idle-console) if this computer should only take work at some times. The preview lists each selected restriction. |
| SSH host | A literal SSH alias or `user@host` and a dedicated absolute checkout directory. |
| Paired worker | Under **Advanced**. Select a paired device and compare the full worker key. Choose [Find this worker on the LAN](direct-worker.md#find-a-worker-on-the-lan), enter the [worker address](direct-worker.md) or use [`relay://IP:PORT`](direct-worker.md#use-a-private-relay), then match the worker directory and slots. Put extra [fallback addresses](direct-worker.md#try-direct-addresses-before-a-relay) in order, separated by commas. |
| Find SSH hosts | Under **Machines**. Crosstown checks the literal aliases in `~/.ssh/config` with your SSH login. Choose the reachable ones and check each name and slot count. Discovery skips includes, quoted or negated lines, and wildcard names. |
| Tailscale | Under **Networks**. Crosstown [finds and checks the machines on your tailnet](connections.md#find-machines-on-your-tailnet). Choose the reachable ones and check each name and slot count. The saved hosts use full MagicDNS names and any host keys the tailnet published. |
| Target TOML | Under **Advanced**. A trusted TOML target body and optionally a new shared provider body, for anything the library does not cover. |
| Catalogue services | The fields on the card. See [Connections](connections.md). |

Paired, SSH, tailnet and imported targets default to explicit selection. Listing aliases or tailnet devices never opens an SSH connection. Only the checks in **Find SSH hosts** and **Tailscale** do, and they run one read-only command. SSH resolves aliases at connection time with your usual settings. Review the effective SSH configuration before using a target. Saving a target does not install workers, authenticate a provider or verify remote capability claims.

### Add a local container

In **Target TOML**, enter the [container target body](../examples/container/target.toml) with a real local image ID and the [provider body](../examples/container/provider.toml) with the trusted client and engine socket. Review the full image ID, minimum runtime and network setting before saving. **Outbound hosts · none** requests offline execution. **Network · engine bridge** allows the default bridge. Saving starts no containers. Use [the container guide](containers.md) to verify the local engine. When submitting work, choose **Run**. This target uses a new checkout every time.

With [downloads enabled](containers.md#approved-image-downloads), review the manifest digest and image ID before saving. The machine card shows **Cache unchecked**, **Image cached** or **Download needed**. **Check target** refreshes this observation without starting a download. Offline guest jobs may still need a host download.

For an [owned container worker](containers.md#run-on-an-owned-worker), load the edited [SSH target body](../examples/container/ssh.toml) in the same form. Leave the provider body empty. The worker owner sets the engine and approved images on the worker. Confirm the image and **Outbound hosts · none** in the preview.

### Connect a provider

To add a [project GitHub App](github-app.md), open [**Target TOML**](images/github-app-setup.png) and put the target fields in the target body, leaving out the `[targets.ci]` heading. For a new provider enter `[github_app]` followed by its `client_id` on a separate line in the provider body. Put any shared labels above that heading. If the provider already exists, just reference its name on the target. Store the signing key using the CLI. Keep the PEM out of both text fields.

The form uses the same fields as [`xt add`](../README.md#adding-machines-and-provider-targets). For the [executor example](external-executors.md#example) enter `batch` as the name. The target body omits the `[targets.batch]` header.

~~~toml
kind = "executor"
provider = "studio"
tags = ["render","sdk=16.10"]
offer = { size = "full" }
slots = 1
included_minutes = 100
max_job_minutes = 5
~~~

For a new provider named `studio`, enter the following shared body. The `[executor]` subtable is relative to the provider.

~~~toml
tags = ["pool=west"]

[executor]
account = "demo"
protocol = ["/opt/studio/xt-adapter"]
env = ["STUDIO_AUTH"]
runtime = "container"
dirty_tree = false
~~~

Use an installed, trusted adapter in place of the example. Use references to environment variables or keychain entries for credentials. Keep token values and private keys out of the form and config. When reusing a provider, leave the shared body empty. A new definition cannot replace an existing provider or change the adapter or labels of a previously configured target. [Machine providers](external-machines.md) follow the same convention with `[machine]`.

## API workflow

See [the OpenAPI contract](local-api.json) for shapes. Use the printed origin and bearer token, an exact matching Origin for POST requests and `Content-Type: application/json`. Both write endpoints require a single explicit Content-Length and accept at most 64 KiB.

1. Read `GET /v1/snapshot` and check `onboard`. `tailnet` in the snapshot counts the machines found and the new ones. For imports, `GET /v1/onboarding/ssh` and `GET /v1/onboarding/tailnet` return names mapped to hosts. `POST /v1/onboarding/machines` with `{"source":"tailnet"}` or `{"source":"aliases"}` lists and checks machines. Add the chosen ones with a `machines` target.
2. POST to `/v1/onboarding/preview` with a target description, for example the following local target.

~~~json
{"target":{"source":"local","name":"here"},"slots":3,"tags":["render"]}
~~~

   To restrict new work on a local target, add `"hours":"19:00-08:00"`, `"idle_for":"10m"` or `"mains_only":true` inside `target`. The review uses the saved names `hours`, `idle_for` and `on_battery`. A mains-only request sets `on_battery` to `false`. Remote workers set their own limits.

3. Review the response. To save, POST the identical bytes to `/v1/onboarding/apply` with the returned revision in a quoted `If-Match` header. A revision belongs to one console session and covers the exact body, proposed config and, for SSH aliases, the source file. Imports resolve the selected names again. If the result changes, preview again.
4. The whole batch is validated and written together. A missing precondition returns 428. A changed preview or failed write returns 409. On a lost response, check the target list and the file before another attempt. An existing target name cannot be added twice.

Crosstown serializes its own writers, preserves the existing file text, and replaces the config atomically with a private file. Keep independent editors closed during saves. Symlinks, multiple hard links and read-only files are refused. Use a separate `XT_CONFIG` for managed files.
