# Connections

Open **Connections** in the tray or run `xt ui --connections`. This private member link can add, edit and disconnect targets, run trusted helpers and adapters, access credentials, install worker helpers and sync paired devices. Keep it on this computer. For setup without provider discovery or connection tests, use `xt ui --onboard`. The ordinary workspace and demo can browse the library. Search for a service or a route such as SSH. The filters narrow results by category. A tick means a target is configured. It says nothing about reachability, credential validity or remaining credit.

![Crosstown connection library and a request awaiting review](images/connections.png)

Select a card, fill in its non-secret fields and choose **Preview**. Verify the destination and target before saving. New connections default to one slot and explicit selection. Saving preserves existing configuration entries. It makes no provider request, starts no job and installs no software. If the file changes after review, review the new settings before saving. For another target on the same account, choose **Reuse provider** on the existing connection. To add several machines at once, choose the **Tailscale** card or **Find SSH hosts**. See [Find machines on your tailnet](#find-machines-on-your-tailnet). For a paired worker, free-form adapter parameters or a custom provider profile, use the cards under **Advanced**: **Paired worker** and **Target TOML**.

## Find machines on your tailnet

When Tailscale is running, a new workspace says how many machines it found, for example “Crosstown found 4 machines on your tailnet. Add them?” Choose the machines, then **Check and add**. Later, the **Tailscale** card and **Find machines on your tailnet** in Connections open the same list. When the tailnet has machines that are not targets yet, the workspace and the [tray](tray.md#how-the-menu-works) say so, for example “2 new machines on your tailnet”.

Crosstown runs [`tailscale status --json`](https://tailscale.com/kb/1080/cli#status). It looks for `tailscale` on `PATH`, then in `/usr/local/bin` and `/opt/homebrew/bin`, then in the Mac app at `/Applications/Tailscale.app/Contents/MacOS/Tailscale`. It waits at most 5 seconds and reads at most 8 MiB. If Tailscale isn't installed, isn't running, is turned off or is logged out, the list says which. The workspace reads the tailnet at most every five minutes to count new machines. It never connects to them in the background.

The list offers online Linux and macOS devices. This computer is left out. Offline devices, other systems such as iOS, Android and Windows, and devices shared in from another tailnet are listed as skipped, with the reason. Machines that are already targets show as added. Crosstown matches them by MagicDNS name or Tailscale address.

Before you choose, Crosstown checks every machine that is not a target yet. It connects at most eight at a time, for at most 10 seconds each, with your own SSH login and settings. One command prints `uname -sm`, the processor count, the memory size and `$HOME`. It installs nothing, sends no project files and starts no worker. Each machine is **reachable**, **unreachable**, **timed out**, **login refused**, **host key unknown**, **host key changed**, **host key mismatch** or **unsupported**. Only reachable machines can be added. Each problem comes with a suggested fix.

Crosstown suggests settings for each reachable machine. Change them before you preview.

- **Name.** The device's hostname in lowercase, with other characters replaced by `-`. If a target or group already has that name, Crosstown adds `-2`, `-3` and so on.
- **Slots.** The smaller of cores ÷ 4 and memory ÷ 8 GiB, between 1 and 8. A machine with 16 cores and 32 GiB gets 4 slots.
- **Tags.** The device's ACL tags without `tag:`. For example, `tag:gpu` becomes `gpu`. Reserved names such as `os`, `arch` and `kind` are left out.
- **Selection.** Machines tagged `tag:crosstown` start selected.
- **Directory.** `~/.local/share/crosstown/work` under the home directory the machine reported. **Remote directory** sets one directory for all of them.
- **Placement.** Explicit, so a run uses the machine only when it names it. **Use these automatically** makes every new target automatic.

**Preview** shows every target in one review. **Save** adds them all in one change. Crosstown reads the tailnet again when you save. If the file changed, or the tailnet changed what would be saved, preview again.

### Host keys from your tailnet

A device that runs [Tailscale SSH](https://tailscale.com/kb/1193/tailscale-ssh) publishes its SSH host keys to your tailnet. Crosstown saves those keys in the target as `host_keys`. For the check and for every later connection, it accepts only those keys. It doesn't fall back to `~/.ssh/known_hosts`. If the machine presents another key, Crosstown refuses to connect and says “The machine presented an SSH host key its tailnet did not publish.” The review shows each key's fingerprint as **Host key from your tailnet**.

These keys are trustworthy for the same reason the device's name and address are. They come from your tailnet's coordination server, through the `tailscaled` on this computer that you signed in to, over its authenticated connection. The device reported them when it joined. Anyone who could change them could also point the name at another machine. Crosstown reads the keys only from `tailscale status`, never from the browser or the command line.

Tailscale SSH means the device's SSH server belongs to Tailscale. Your tailnet's access rules decide who may log in, so there are no keys to copy and no `authorized_keys` to edit. A rule in check mode may ask you to sign in again in a browser. Run `ssh` to the machine once from a terminal, then check again. A device without Tailscale SSH uses your usual SSH keys and `known_hosts`, as any SSH target does.

### Find machines from the terminal

```sh
xt discover tailscale --all
xt discover tailscale --all --json
xt discover tailscale --all --add build studio
xt discover tailscale --all --add build studio --apply
```

`--all` lists and checks the machines. `--add` takes device names or MagicDNS names, checks only those and shows the review. Repeat with `--apply` to save. `--auto` makes the new targets automatic. `--work-dir DIR` sets one directory for all of them. `--select-tag TAG` changes the tag that starts selected. `--include-shared` also offers devices shared in from another tailnet. `xt discover ssh --all` does the same for the aliases in `~/.ssh/config`, as the **Find SSH hosts** card does. Only a member can find machines. An agent can still request a connection with `xt connect tailscale --request` for a member to approve.

## Choose slots and placement

**Concurrent slots** limits how many jobs the target can take at once. Start with the number your machine or provider can support. A slot can stay unavailable because of a lease, memory pressure, missing capabilities or a spending limit. Adding slots leaves the shared allowance unchanged. Use one local target per machine so clients count its capacity once.

**Placement** defaults to `explicit`. Select the target with `xt run -t NAME` or through a group. A member can choose `automatic` to include this target when no destination is named. For a remote target, check that it may receive the project files. The review warns when the worker is also eligible for intercepted commands through [worker overflow](#use-an-owned-worker-for-overflow). A fixed overflow list can include a worker even when ordinary placement is explicit.

Review a local connection that can take three concurrent jobs before saving it.

```sh
xt connect local --name desk --set slots=3 --set placement=automatic --dry-run
```

For an existing connection, check the effective count on its card under **Targets** or in `xt connections --json`. Connections without a saved slot count use the connector default, which is four for CI jobs. Editing preserves the effective count unless you change it. Review a reduction with `xt edit-connection desk --set slots=2`. Add `--apply` when ready. All slots must be idle, including the ones you plan to remove.

### Set local working hours

On the local card, choose when this machine can accept new work. All three restrictions start off. A member can set them together or separately. They apply to both explicit and automatic jobs. A running job continues when the window closes.

- `hours=19:00-08:00` allows work overnight in UTC. Use two different 24-hour times.
- `idle_for=10m` waits for ten minutes of console inactivity.
- `power=mains-only` waits for confirmed mains power. Use `power=any` to allow battery power again.

For example, review overnight operation with `xt edit-connection desk --set hours=19:00-08:00 --set idle_for=10m --set power=mains-only`. To remove the restrictions, clear the two text fields and choose **any**, or use `--set hours= --set idle_for= --set power=any`. A missing power or idle reading keeps a required check closed. See `owner_wait` in `xt targets --json` for the reason. Set a remote machine’s policy on the worker itself.

## Reuse a provider

On its card under **Targets**, choose **Reuse provider** on a CI runner, Docker engine, job adapter or machine adapter saved through the library. Give the new target a name, choose a different project, runner, image or offer, then review and save. Check the inherited labels and minute rate against the new hardware. Each target has its own capacity. The new one starts with one slot, explicit placement and no warm pool. Check the combined slot count against your account limit.

For example, use the account behind `checks` for a second project. The first command shows a review. The second saves it.

```sh
xt reuse-connection checks batch --set repo=team/other
xt reuse-connection checks batch --set repo=team/other --apply
xt connections --json
```

Both targets use the same provider ID, credentials and any included minutes. Existing usage counts across the pool. Creating an independent connection instead would create a separate pool. Check the destination’s permissions before sending code, particularly for private repositories. Saving neither creates a machine nor grants agent access.

The member view shows which targets share the provider. Each can be edited separately. While more than one remains, provider settings such as sign-in, adapter paths, shared tags and included minutes stay fixed in the form. Disconnecting one keeps the provider for the others, even if you remove the original target. Disconnecting the last removes its provider settings. Stored credentials and usage history remain. Custom configurations still use the configuration file.

Use matching versions of Crosstown on clients sharing a configuration. Older clients may reject the `catalog_origin` field saved on a new target.

## Label a connection

Use **Target tags** for facts about one destination. For instance, `render, sdk=16.10` lets a job request a renderer with a particular SDK. If the service creates a pool, **Provider tags** can describe facts shared by every target in that pool. Both fields accept comma-separated names and `key=value` pairs. You can declare several versions of the same SDK. Only use labels you have verified. Anyone with access to this target can read them.

```sh
xt connect ssh --name studio --set host=builder --set work_dir=/srv/xt \
  --set platform=linux-arm64 --set tags=render,sdk=16.10 --dry-run
xt connect github --name checks --set repo=team/xt-runs \
  --set provider_tags=region=west --dry-run
```

Review the settings and omit `--dry-run` to save. A job can then use `xt run -t studio --need render --need 'sdk>=16.2' -- make test`. Keep comparisons on the job. A tag can affect placement but cannot grant access, enable connector features or override platform or runner preset details. Use `tool:` when a fresh software measurement is required.

The target's card under **Targets** (expand **Capabilities**), `xt connections --json` and MCP `xt_connections` show the target and provider tags separately. Target tags include the selected runner’s preset labels. **Edit** exposes only custom labels. Switching runners replaces the preset labels and keeps your custom ones. To replace a list, supply all the custom labels you want to keep. To clear it, empty the field or review `xt edit-connection studio --set tags=` and add `--apply` to save.

## Use an owned worker for overflow

Under **Targets**, eligible workers show which classes of intercepted commands can move there. Choose **Settings → Command interception → Worker overflow** to [select destinations](console.md#choose-overflow-workers). This requires a setup link. The worker and this computer must both be configured. The list reflects configuration only. The shell must use the shims and the job must still pass live placement and permission checks.

`xt connections --json` and MCP `xt_connections` report `overflow.selected` and `overflow.classes` for eligible workers visible to the caller. A scoped agent can read the matches. Only a member can change where other shells send their source.

## Choose a route

| Route | What you need |
| --- | --- |
| Local | One target for this machine. Avoid double counting its capacity. |
| Docker | A trusted absolute client path, local socket and full image ID. [Local containers](containers.md) start with networking disabled. |
| SSH | An existing machine, its actual OS and architecture, SSH access and a dedicated writable directory. Choose an alias from your local SSH config or enter a host. Cloud and private network cards use this route. Some cards can [list running hosts](#cloud-hosts) through your provider CLI. They do not create VMs or manage cloud accounts. Check with `xt targets --probe NAME` before a build. This can install a matching worker. |
| GitHub Actions | A private runs repository with the Crosstown workflow, an enabled runner and credentials. Use `GITHUB_TOKEN`, GitHub CLI or a keychain import for a runs repository. Choose **github-app** for a single private project. |
| CircleCI | Private runs repository, project slug, pipeline definition ID, `CIRCLECI_TOKEN` or a keychain import, and separate repository push access via `GITHUB_TOKEN`. |
| Job protocol | A trusted, installed [job adapter](external-executors.md) with its runtime and a keychain-backed token variable. |
| Machine protocol | A trusted, installed [machine adapter](external-machines.md) with a keychain-backed token variable, worker platform, SSH user, trusted host keys and directory. |
| Built-in API | A provider account and API key for a driver built into Crosstown, such as [boat](boat.md) or [Amazon EC2](aws.md). No adapter to install. |

Each CI preset creates a separate pool limited to included minutes. Zero is the default and blocks dispatch until you assign confirmed minutes. Check runner pricing, workflow and spending policy before dispatch. For adapters, confirm the remaining included minutes after outside use and set a per-job limit. Use a single pool for each allowance. Use advanced setup to attach more targets to that pool.

Keep credentials out of connection fields, CLI arguments and requests. Follow the displayed `xt login PROVIDER --token-stdin` instruction using a trusted pipe for keychain imports. For CircleCI, selecting **keychain** stores the API credential separately from Git push access. The setup review shows the provider name. Login and worker checks have their own reviews.

## Choose a runner

Open **Connections** and choose a GitHub Actions service. Confirm which runners your organisation has enabled for the repository. Select a size or enter a custom label. Review the architecture, capability tags and included minutes per runner minute before saving.

| Service | What to check |
| --- | --- |
| [Tesser](https://tesser.sh/docs/reference/rules#github-actions) | Choose a clean disk unless later jobs may read earlier files. Check the size against your plan. An admin must [connect the organisation](https://tesser.sh/docs/github-actions) first. |
| [Depot](https://depot.dev/docs/github-actions/runner-types) | Choose x64 or Arm and check the suggested minute multiplier against your plan. |
| [Blacksmith](https://docs.blacksmith.sh/blacksmith-runners/overview) | Match the architecture and CPU count to your runner group. Confirm the rate before allocating minutes. |
| [boat CI](boat.md#run-github-actions-on-boat-ci) | Larger sizes need a larger boat plan. Add `/debug` or `/from=SNAPSHOT` to a label if you need them. An admin must install the boat CI GitHub App first. |

Crosstown uses the selected profile to set the platform, pool, image and CPU tags. A custom label without a matching profile provides no hardware information. A runner minute uses one included minute unless the profile supplies a multiplier or you enter a rate. For example, ten minutes at `minute_rate=2` uses twenty included minutes. This estimate covers job duration. Providers may also charge for machine uptime or disk operations. Keep provider spending limits in place.

For a private project, register a dedicated GitHub App with read and write access to Actions and Contents and read access to Metadata. Enter the public client ID and optionally pin the installation ID. Leave included minutes at zero during setup. Here is the same review in a terminal.

```sh
xt connect tesser --name builds --set repo=team/project \
  --set runs_on=tesser-2vcpu-no-snapshot --set auth=github-app \
  --set client_id=Iv1.example --dry-run
```

Replace the example values. Omit `--dry-run` to save. Import the private key from a trusted terminal. This replaces the key for that client ID.

```sh
xt setup github --target builds --store-key < /private/path/to/app.pem
```

On the target's card under **Targets**, open **Runner setup**. Choose **Find installation link** to verify the App identity using the keychain and GitHub. Follow the link to GitHub and grant access only to the selected project.

For either credential setup, use **View workflow** and **Download xt.yml** or print the same file with `xt setup github`. Review it and merge it as `.github/workflows/xt.yml` on the default branch and the selected branch if different. Crosstown never uploads it from this screen. Run **Test connection** before assigning minutes. This checks the private repository and workflow without starting a runner.

## Choose adapter offers

An offer tells an installed job or machine adapter which resources to request. Use only public options supported by your adapter. For example, if the same machine is available in two regions, enter `size=large,region=west` in **First choice**. Choose **Add fallback** and enter `size=large,region=east`. The up arrow moves a choice earlier. Review the order before saving. A blank first choice with no fallbacks uses the adapter default.

Every offer must be distinct and use the same keys. Check that the platform, capabilities, permissions and billing terms hold for every choice. Only advertise tags common to all of them. Crosstown checks the structure locally. It cannot verify your provider’s pricing, image contents or region policy during setup.

From the terminal, give `--set` one quoted string. Commas separate options and `|` separates offers. Use short identifiers containing letters, digits, dots, dashes or underscores. For longer or more complex values, use **Advanced setup**.

```sh
xt connect executor --name batch --set adapter=/opt/bin/xt-adapter \
  --set account=builds --set token_env=BUILD_TOKEN --set runtime=container \
  --set included_minutes=60 --set max_job_minutes=10 \
  --set 'offer=size=large,region=west|size=large,region=east' --dry-run
```

Replace the example settings and confirm your included minutes before omitting `--dry-run`. All choices use the same provider allowance and job limit. Crosstown tries another offer only when the adapter explicitly reports no capacity before dispatch. An error or unknown capacity stops selection. Once a machine request or job submission begins, a lost reply requires recovery of that attempt. Check `xt record RUN` for `provider.unavailable_offers` and the selected `machine.offer_index` or `executor.offer_index`. The first offer has index zero.

To change the order, use **Edit** or pass the complete list to `xt edit-connection batch --set 'offer=size=large,region=east|size=large,region=west'`. Restore the adapter default with `xt edit-connection batch --set offer=`. Review the change before adding `--apply`. Agents can propose the same list through `xt_connect` or `xt_edit_connection` as one item in `set`. A member must approve it.

## Review limits and machine settings

For an installed job or machine adapter, enter the pool’s confirmed allowance and the longest job you want to accept. Use a single pool per account. Crosstown counts previous usage and active reservations against that allowance at dispatch. Saving a connection neither reserves minutes nor starts a machine.

A member can set a billing minimum and rate. For a nonzero allocation, Crosstown rounds seconds up to whole minutes, applies the minimum, then multiplies by the rate. A ten-minute limit with a fifteen-minute minimum at twice the rate needs **30 included minutes**. The review shows this maximum before saving and refuses settings that exceed the pool allowance. Set the terms for every offer you include. The default minimum is zero and the default multiplier is one.

For a machine adapter, check three more settings.

- **SSH host key authority** defaults to the local known hosts file or host CA. Choose `provider` only when the authenticated adapter supplies verified keys and a port for the rental. This mode ignores local SSH configuration.
- **Rental image watchdog** defaults to off. Choose `required` only for an [image with the watchdog installed](rental-watchdog.md). Both paths refer to the rented machine. The heartbeat timeout defaults to 60 seconds and can range from 6 seconds to 10 minutes. If supplied, maximum uptime must cover the job limit. The provider must independently enforce a fixed expiry even if the machine never boots.
- **Warm pool** defaults to off. Choose `one-slot` to allow a member to start [a warm pool](warm-pools.md) with `xt warm NAME`. Idle time consumes minutes. A UTC window can cross midnight and must last at least two minutes. Leave it blank for all day. Stop the supervisor before editing or disconnecting the target.

This example previews a machine connection without contacting a provider.

```sh
xt connect external --name rental --set adapter=/opt/bin/xt-adapter \
  --set account=team --set token_env=BUILD_TOKEN --set platform=linux-arm64 \
  --set user=builder --set work_dir=/srv/xt --set included_minutes=30 \
  --set max_job_minutes=10 --set minute_rate=2 --set minimum_minutes=15 \
  --set host_keys=provider --set watchdog=required \
  --set watchdog_xtd=/opt/crosstown/xtd --set watchdog_socket=/var/lib/xt-watch/beat \
  --set lease_ttl=30s --set uptime_max=12m --set warm=one-slot \
  --set warm_hours=22:00-06:00 --dry-run --json
```

Read `targets[0].adapter_limits` in the setup response or `adapter_limits` in an edit review. The maximum describes one allocation. A warm machine can serve multiple commands during that allocation.

## Rent a sandbox with a built-in driver

Some providers are built into Crosstown, so there is no adapter to install. Crosstown calls the provider's API with your key. It creates one machine for each job and deletes it afterwards. The same rules apply as for a machine adapter: included minutes, the job limit, offer order, recovery, `xt sweep` and the ledger.

| Service | Service ID | Provider name | Offers | Guide |
| --- | --- | --- | --- | --- |
| boat | `boat` | `boat-NAME` | `size` | [boat](boat.md) |
| Amazon EC2 rental | `ec2` | `aws-NAME` | `region`, `type`, `arch`, optional `ami` | [Amazon EC2](aws.md) |

```sh
xt connect boat --name sandbox --set account=team \
  --set 'offer=size=large|size=default' \
  --set included_minutes=60 --set max_job_minutes=10 --dry-run
xt login boat-sandbox --token-stdin
```

Crosstown pins each machine's host key from the provider, or, for EC2, the host key it gave the instance at launch. Every job gets its own login key, so you set no SSH user, host key or port. For boat the rate defaults to that of the largest size you list. For EC2 you set it, since Crosstown reads no AWS prices. An EC2 instance also has an EventBridge Scheduler schedule that terminates it at the job's expiry. If a provider says it is full or asks you to wait, Crosstown tries your next offer. It leaves that provider alone until the wait is over, so a group can use another target in the meantime.

## Sign in to an adapter

For a job or machine adapter, choose **oauth** if the provider supports [public clients with PKCE](provider-login.md). Enter the registered public client ID, both provider URLs and any requested permissions separated by spaces. Use the registered callback port on `127.0.0.1`. The default is `28711`. Use `0` only if the registration accepts a dynamic port. Never enter a client secret.

Saving the connection does not contact the provider. Choose **Sign in** on the target's card under **Targets**, check the two destinations and permissions, then follow the link. **Check sign-in** reads the local credential store on demand. The displayed result is shared by targets on that profile in this console session. It shows the time of the check and any known expiry. **Renew sign-in** opens a new review. Imported tokens use the same terminal command as their original import.

A member can also review adapter settings from the terminal. Substitute the adapter path and public registration details for your provider.

```sh
xt connect executor --name jobs --set adapter=/opt/bin/xt-adapter \
  --set account=builds --set token_env=BUILD_TOKEN --set runtime=container \
  --set included_minutes=60 --set max_job_minutes=10 --set auth=oauth \
  --set client_id=public-app --set 'scopes=jobs:read jobs:run' \
  --set authorize_url=https://accounts.example.org/authorize \
  --set token_url=https://accounts.example.org/token --dry-run
```

After saving, use `xt login adapter-jobs` for browser sign-in and `xt login adapter-jobs --status --json` to check the stored credential.

## Find a destination

### Cloud hosts

Choose a cloud card and select **Find running hosts**. Review the command displayed on the card first. Crosstown runs the installed provider CLI with its current sign-in and defaults. Check the active account and location in that CLI. If the tray cannot find it, open `xt ui --connections` from a terminal with the CLI on your PATH. Browsing cards, listing SSH aliases and saving a target make no cloud request.

| Service | Service ID | Inventory command |
| --- | --- | --- |
| [Amazon EC2](https://docs.aws.amazon.com/cli/latest/reference/ec2/describe-instances.html) | `aws` | `aws ec2 describe-instances` in the active region |
| [Amazon Lightsail](https://docs.aws.amazon.com/cli/latest/reference/lightsail/get-instances.html) | `lightsail` | `aws lightsail get-instances` in the active region |
| [DigitalOcean](https://docs.digitalocean.com/reference/doctl/reference/compute/droplet/list/) | `digitalocean` | `doctl compute droplet list` in the active context |
| [Google Compute Engine](https://docs.cloud.google.com/sdk/gcloud/reference/compute/instances/list) | `google-cloud` | `gcloud compute instances list` in the active project |
| [Hetzner Cloud](https://github.com/hetznercloud/cli/blob/main/docs/reference/manual/hcloud_server_list.md) | `hetzner` | `hcloud server list` in the active project |
| [Linode](https://techdocs.akamai.com/linode-api/reference/get-linode-instances) | `linode` | `linode-cli linodes list --json --all-rows` in the active profile with [all pages](https://github.com/linode/linode-cli/blob/dev/linodecli/helpers.py) |
| [Microsoft Azure](https://learn.microsoft.com/en-us/cli/azure/vm#az-vm-list) | `azure` | `az vm list --show-details` in the active subscription |
| [Scaleway](https://www.scaleway.com/en/developers/cli/instance) | `scaleway` | `scw instance server list` using your CLI’s zone settings |
| [Vultr](https://docs.vultr.com/reference/vultr-cli/instance/list) | `vultr` | `vultr-cli instance list --per-page 500 --output json` in the active account |

The [Linode response](https://www.akamai.com/cloud/guides/import-existing-infrastructure-to-terraform) can include several addresses for one instance. Each eligible address gets its own row. For Vultr, the picker requires both an active subscription and running power state. It checks the [reported instance count](https://github.com/vultr/vultr-cli/blob/master/cmd/instance/printer.go) before showing any hosts. If the response is incomplete or the account has more than 500 instances, use an SSH alias.

The picker shows running machines with a public IPv4 address. Check the instance ID and address, especially if a machine has several interfaces. Use an SSH alias for a private network, IPv6, a jump host or a nonstandard port. A host with no suitable address stays out of the list. The lookup stops if two entries claim the same address.

Choose a machine and optionally enter its SSH username. **Detect platform** runs the inventory command again and requires the same ID and address before opening SSH. It uses the host key you already trust. Review the SSH address, platform and dedicated directory before saving. Crosstown saves a **fixed SSH destination**. It does not follow IP changes or continually check the cloud instance ID. Use a stable address or SSH alias, and check it again after a replacement. The provider remains responsible for the machine’s lifecycle and charges.

For example, the first command below prints eligible hosts. Substitute a returned `instance` and `fields.host` in the second command. Use your actual SSH login and directory in the last command.

```sh
xt discover aws --source provider --json
xt discover aws --source provider --instance i-123 --inspect builder@203.0.113.17 --json
xt connect aws --name studio --set host=builder@203.0.113.17 \
  --set work_dir=/srv/xt --set platform=linux-arm64 --dry-run
```

Omitting `--source provider` keeps the normal SSH alias lookup. Only a member can list the provider account. An agent can request a connection with the destination left for the member to choose.

### SSH and tailnet devices

**Choose an SSH alias** lists literal names from `~/.ssh/config`. To add one tailnet device by name, open the Tailscale card, choose **Enter a tailnet name instead**, then **Choose a tailnet device**. It reads `tailscale status --json` and fills the full MagicDNS name. Neither list logs in to a worker.

Select a destination and review its name. **Detect platform on …** runs `uname -sm` over SSH with your current login and a trusted host key. Only use trusted SSH settings, including any proxy commands. Crosstown fills the OS and architecture and checks whether this installation has a matching `xtd`. This step sends no project files and installs nothing. You can also enter a host and choose its platform manually.

```sh
xt discover ssh
xt discover ssh --inspect builder --json
xt discover tailscale
xt discover tailscale --inspect builder.example.ts.net --json
```

Replace the examples with hosts from the list. For a device that publishes host keys, `xt discover tailscale --inspect` accepts only those keys. Use the full destination from `items[].fields.host` for `--inspect`. The result adds `fields.platform` and a local `worker` status. If the worker is missing or invalid, install a matching release or use an explicit `xtd_path` in the target file. Check with `xt doctor --ssh --offline`. A matching local file alone does not establish that the remote user can install it.

For a native SSH target with both OS and architecture set, Crosstown checks the platform again before uploading a helper or source for new work. If the host changes, check where the alias points before editing the connection. A failed **Test connection** can report `worker_platform_mismatch`, `worker_unavailable` or `worker_unreachable`. A full connection test can install the helper.

### GitHub repositories

For GitHub Actions and its runner presets, choose **github-cli** or **environment**, then **Find private repositories**. The first option uses [your signed-in GitHub CLI](https://cli.github.com/manual/gh_auth_token). The second uses `GITHUB_TOKEN` from the process running the console. If the tray lacks your shell environment, run `xt ui --connections` from that shell.

The lookup calls [GitHub’s repository list](https://docs.github.com/en/rest/repos/repos#list-repositories-for-the-authenticated-user) one page at a time. It excludes archived, disabled and known read-only repositories. Select a repository to fill in its name and workflow branch. Check that the branch holds the intended workflow. Listing a repository does not establish runner access. You can enter a private repository manually, including when you plan to import a keychain token after saving.

## Test a connection

Choose **Test connection** beside a target. Check the destination and approve the specific operation. The CLI equivalent is `xt check-connection NAME --json`. The command returns exit 0 on success and 1 on a failed test. A failure includes a suggested fix. No target is held or released, no job is submitted and no machine is started or stopped.

- An owned worker test refreshes capacity and inventory. It may install a matching helper or sync signed device rosters. Container and VM checks inspect their configured runtime.
- GitHub verifies repository privacy, workflow activation and path, then compares the file on the selected branch with this version of `xt`. If it differs, open **Runner setup** to compare the generated file before merging changes. For an unavailable workflow, check the default branch and Actions access first. CircleCI checks account access. Neither dispatches a build.
- Machine and job adapters list inventory in offer order. **Passed** means the inventory check succeeded. Every offer may still be full. **Capacity at check time** shows each choice as available, full or unreported. A single offer may omit capacity. With fallbacks, a missing or ambiguous answer fails the check and discards the partial list. A run checks capacity again before committing.
- Oracle reads the instance without settling a session or changing the bill.

The dashboard and `xt connections --json` show the last result, scope and time. For adapters, `last_check.offer_available` is an ordered list of `true`, `false` or `null` values. The first entry corresponds to the first choice. The field is absent on failure, on older checks and for other connectors. Agents can read `last_check.issue` and `last_check.hint`. For example, `workflow_changed` means Crosstown read the file and its contents differed. A missing or null issue means there is no specific diagnosis. Raw provider replies are never saved in the check. A changed destination hides the old result. A passed check is historical evidence. Capacity and credentials can change afterwards. A member must explicitly retry.

## Edit or disconnect

Open **Connections…** from the tray or run `xt ui --connections`. Under **Targets**, choose **Edit** to change a destination, sign-in method or included minutes. Check each old and new value and the agents keeping access. The name and billing pool stay fixed. Editing a GitHub runner’s authentication keeps its existing usage against that pool. If the target receives overflow, changing the host can redirect future intercepted commands. Review the destination or remove the worker from the overflow list first. Run **Test connection** again after saving.

**Disconnect** removes the saved target and its dedicated provider settings from this computer. The remote machine, provider account, stored credentials, run history and ledger remain intact. If you want to remove a stored credential too, use `xt login PROVIDER --forget` before removing or changing the profile. Check other clients that may still depend on it.

Crosstown can manage settings it can reproduce from the library. Custom configurations and manually shared provider definitions still use the configuration file. Before disconnecting, remove references from groups, interception rules, agent grants and templates. Queued commands, active slots, leases, unfinished cleanup and checks in progress can prevent a change. Let the work finish and review again. All clients must use the same state directory for these checks.

The terminal commands show the proposed change first. Repeat with `--apply` to save. Use `--json` for a machine-readable review. These examples assume an existing target called `checks`.

```sh
xt edit-connection checks --set branch=release/jobs
xt edit-connection checks --set branch=release/jobs --apply
xt disconnect checks
```

## Terminal

```sh
xt connections --search CI
xt connections --search tesser --json
xt discover aws --json
xt discover tesser --auth github-cli --page 1 --json
xt connect tesser --name checks --set repo=team/xt-runs --set auth=github-cli --dry-run
xt connect aws --name builder --set host=buildbox --set work_dir=/srv/xt --set platform=linux-arm64 --dry-run
```

Omit `--dry-run` to save. Each field is a separate `--set key=value`. The JSON list gives field names, defaults, choices, member-only inputs and visible configured targets. The service ID is descriptive. Routing and admission still use the connector, capability tags, measured software and spending rules.

## Agent requests

Call `xt_connections` with `{"search":"tesser"}`, then `xt_connect` with the following arguments.

```json
{"service":"tesser","name":"checks","set":["repo=team/xt-runs","auth=keychain"]}
```

The terminal equivalent is `xt connect tesser --name checks --set repo=team/xt-runs --set auth=keychain --request`. Omit fields marked `member_only`. The member chooses local executables, sockets, adapter sign-in details and CI allowances. Only a proposal is written to the local state directory. MCP always uses this mode.

An agent may omit a discoverable destination and fields marked `detected_by` so a member can choose them privately. For example, `xt connect tailscale --set work_dir=/srv/xt --request` lets the member select the host and detect its platform. This request never runs SSH or reads the device list. To request a check, call `xt_check_connection` with `{"target":"checks"}` or run `xt check-connection checks --request`. This queues a review. No provider access occurs until the member approves. Read `targets[].last_check` from `xt_connections` for the dated result.

To suggest a change to a visible catalogue target, call `xt_edit_connection` with `{"target":"checks","set":["branch=release/jobs"]}` or `xt_disconnect` with `{"target":"checks"}`. In the terminal, add `--request` to `xt edit-connection` or `xt disconnect`. The member sees the proposed changes before saving. Disconnecting requires the member to remove any grants for that name first.

To request another target for the same account, inspect `targets[].reuse.fields` in `xt_connections`. When available, call `xt_reuse_connection` with `{"target":"checks","name":"batch","set":["repo=team/other"]}` or use `xt reuse-connection checks batch --set repo=team/other --request`. A member reviews the shared provider and the new destination before saving. A restricted agent receives only field names for reuse.

Each caller has one pending setup request, one edit, reuse or disconnect request and one pending check per state directory. A configuration change invalidates pending edits, reuse requests and disconnections. They also expire after one hour or when the grant is revoked. A new proposal replaces the previous one. Open the same config and state in **Connections** with setup access to review it. Setup requests disappear when the target name is configured, the grant is revoked or one hour passes. Checks disappear after a new result, a destination change, revocation or one hour. A proposal cannot change an agent grant. Use an authorised target name when running a job.

## Extending the library

Add a record to [the catalogue](../src/onboard/catalog.json) for a service using an existing route. The ID is stable, the title and summary are display text, and the kind selects the field definitions and validation in [the shared setup code](../src/onboard/connections.rs). An SSH service can set `inventory` to `tailnet` to use MagicDNS peers instead of local aliases. A GitHub runner may supply a default label, size profiles and `runner_options`, the suffixes a label may take after `/`. An entry ending in `=` takes a value. An external card may name a built-in `driver`. The catalogue contains no executable code. Use a trusted adapter for a new API, or add a driver under [src/external/driver](../src/external/driver.rs).

### Add a cloud host lookup

Set `cloud` on an SSH card to a key from [the bundled inventory profiles](../src/onboard/inventories.json). Multiple cards can share a profile. Profiles ship with the executable. A connection request or local configuration file cannot provide its own command or response selectors.

1. Set `argv` to a reviewed, read-only JSON listing command. The picker displays these exact arguments. Choose the command’s complete listing mode where available. For a bounded page, set `total` to the JSON pointer for the full count so a partial response fails before SSH.
2. Supply `collection` as a sequence of JSON pointers to arrays. Use `[""]` for a root array. Specify the machine ID and display name fields. Set `running` to the status checks that must all match.
3. Set `address` to the IPv4 field on each machine or on entries from `networks`. For a list of plain addresses use the empty pointer. Use `network_filter` to select public networks when private networks appear alongside them. Provide a short `unavailable` hint that can be displayed without revealing the CLI response.
4. Add the exact command, a running machine, an unavailable machine and private metadata to the [inventory fixtures](../tests/onboard.rs). Check the shared [reader](../src/onboard/cloud.rs), `cargo test --test onboard --test mcp --test api` and the [browser walkthrough](../tests/standalone-connections.mjs) before shipping.
