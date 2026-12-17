# External machine providers

A trusted program on the submitting machine supplies a temporary SSH host. Crosstown sends a Git snapshot, runs the command through native `xtd`, streams its output, collects the requested files and releases the machine. By default each job gets a new resource and a unique name. The adapter never receives the source tree, command line or command environment as part of its request.

**External machines are limited to included minutes.** `xt` enforces this at placement and when reserving a slot, including for a named target and `--paid always`. Paid execution stays disabled until a live run has proven that cancelled and crashed leases leave nothing behind, and an orphan sweep exists. The allowance comes from your configuration and local ledger. Account for usage outside Crosstown when setting it.

This interface covers providers that can give Crosstown a machine with SSH access. Services that run commands exclusively through a vendor API can use [an external executor](external-executors.md). For sequential commands on a shared rental, use a [warm pool](warm-pools.md). The original expiry stays fixed.

Some providers are built in, so you don't need an adapter. Set `driver` in place of `protocol` or `cli`, as with [boat](boat.md) or [Amazon EC2](aws.md). A driver goes through the same lifecycle and gives the same guarantees: intent before creation, pinned SSH, recovery, sweep, the ledger and offer order. It makes a login key for each lease and pins the host key the provider reports, or the one it gave the machine, so it takes no `identity`, `port` or `user`.

[Provider sign-in](provider-login.md) can supply the `STUDIO_TOKEN` variable in this example from the member’s keychain. The adapter receives the variable during provider calls. The SSH client and workload do not inherit it.

## Configure an offer

The examples below use a fictional provider. Substitute an installed adapter and an account identifier. Keep the executable and configuration under the control of the person paying for the machines.

```toml
[providers.studio]
tags = ["pool=west", "render"]
start_time = "40s"

[providers.studio.machine]
account = "team-builds"
protocol = ["/opt/studio/bin/xt-machine"]
env = ["STUDIO_TOKEN"]
dirty_tree = false

[targets.render]
kind = "external"
provider = "studio"
offer = { size = "large", region = "west-1" }
tags = ["sdk=16.10"]
user = "builder"
work_dir = "/srv/xt"
os = "linux"
arch = "arm64"
xtd_path = "/opt/crosstown/bin/xtd-linux-arm64"
auto = false
slots = 1
max_job_minutes = 30
included_minutes = 120
minute_rate = 1
minimum_minutes = 1
```

Use separate targets for offers with different capabilities, access policies or prices. The provider name identifies the shared billing pool. Use consistent units and allowances across targets in that pool. Put only non-secret values in `offer`. The provider gets those string values as data. Declare environment variable names in `machine.env` for adapter credentials. The adapter runs in `/` with a fixed system PATH, C locale and the variables you select. Keep credentials out of command arguments. Crosstown refuses to pass the named adapter variables to the workload and removes them from SSH and the Git transport environment.

The image needs a reachable SSH server, a trusted host key or host certificate, Git, Bash, tar and a supported native worker. Choose `xtd_path` for the destination platform. For a matching OS and architecture the client can use its sibling `xtd`. For temporary machines Crosstown requests strict host key checking and disables SSH multiplexing, agent forwarding and configured port forwarding. Preconfigure trusted host keys or a host CA. A custom SSH wrapper must honour those options. Provider addresses must be hostnames or IP addresses. Set `user` and `port` separately.

The optional [startup estimate](../README.md#choosing-between-available-targets) applies across the provider. Set `start_time` on a target to override it. Omit both values to learn the time from acquisition through SSH and helper readiness across recent completed runs. This estimate affects placement only.

An address can appear before the machine accepts connections. After recording the provider ID, Crosstown waits up to two minutes within the job deadline. It polls for an address and probes it with `uname -sm` over SSH. SSH exit 255 causes a retry with backoff. Cancellation, a failed remote command or malformed platform output stops the wait. When set, `os` and `arch` must match the probe. Use `macos` for Darwin, `arm64` for aarch64 and `x64` for x86_64.

Before handing the machine to the worker, Crosstown checks the account, lease, name, immutable ID and address again. If that check fails, no helper or project files are sent. Cleanup makes its own identity check. A replacement machine is left alone. An unchanged machine whose address moved can still be released by ID. Provider inspection and SSH authentication are separate checks. An inventory response cannot authenticate a host.

A provider must enforce the absolute expiry even if the client disappears. Use a CLI only when it can enforce that expiry, give each machine an immutable ID and return a complete authoritative listing. An adapter is trusted code. Crosstown cannot independently prove a vendor will honour its promises.

## Pin SSH keys from the provider

Use `pinned_ssh = true` in `[providers.studio.machine]` when the provider returns SSH host public keys and a port for each machine. This applies to all offers on the provider. Require it at placement with `--need cap:pinned_ssh`. A tag alone cannot enable the feature.

The provider becomes the authority for the host keys. Authenticate the provider API and verify the machine's identity, lease and account before returning any endpoint. Do not harvest keys from the network address itself. A dishonest provider or local adapter can substitute its own endpoint. Use the existing preconfigured host keys or host CA instead when independent trust is required.

For a JSON adapter, omit the address or return `null` until the endpoint is complete. Then return a positive integer `port` and `host_keys` alongside `address` on every `present` inspection. The public key below is a fixture.

```json
{"version":1,"operation":"inspect","account":"team-builds","ok":true,"state":"present","name":"xt-0123456789abcdef0123456789abcdef","lease":"261215-132234-ab12cd34","id":"machine-472","address":"192.0.2.4","port":3222,"host_keys":["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINdamAGCsQq31Uv+08lkBzoO4XLz2qYjJa8CGmj3B1Ea"]}
```

For a declarative CLI, add the following JSON Pointers to the existing `machine.cli` table. Read the values from the individual machine in the provider's listing. The field names are examples.

```toml
address = "/ip"
port = "/sshPort"
host_keys = "/hostKeys"
```

Supply 1–16 different Ed25519, RSA or ECDSA host public keys in canonical OpenSSH format. Use only the algorithm and base64 payload, without comments or options. An explicit target `port` must match. Invalid keys, missing pins on an assigned address and changed endpoints stop delivery. Reordering the same keys is fine. Cleanup still checks the immutable resource identity even if the provider has dropped the SSH connection details.

Crosstown gives [OpenSSH](https://man.openbsd.org/ssh_config#HostKeyAlias) a temporary known-hosts file keyed by the claim name. It requires strict checking, disables global known hosts and ignores local SSH configuration. Set `user` and `identity` on the target as needed. Leave `ssh_options` unset. A custom `ssh` must be a single trusted executable that honours the supplied options. The client checks the full endpoint again after the platform probe and retains the same pins for transfer, watchdog renewal and job control. It removes the temporary file when the last handle closes. A hard client crash can leave a private file containing public keys in `/tmp`, never reused for another claim.

The signed record includes `provider.ssh.port` and `provider.ssh.allowed_fingerprints` after successful verification. These fingerprints describe the allowed set. They do not identify which key OpenSSH negotiated.

## Inspect, run and recover

```sh
xt targets --json
xt left render --timeout 5m
xt run -t render --paid never --timeout 5m --need render --need 'sdk>=16.2' -- make test
xt usage --json
xt sweep render
```

Listing targets and checking the allowance use local records. `xt doctor` checks the provider's list operation. A matching run can consume real resources even when setup fails. Only configure included minutes you have verified are available. Leave `price_per_minute` unset. The connector accepts committed trees by default. To allow edits, enable `machine.dirty_tree` and use `--dirty` on the individual run. Run secrets, hardware probes, interactive sessions, persistent caches and `--keep` are unavailable.

`max_job_minutes` includes one minute for cleanup. Crosstown reserves the requested timeout rounded up to minutes plus that minute, or the full maximum when the request has no timeout. The configured minimum and rate apply to the resulting reservation. For the example above, a five-minute request reserves six units. The job deadline covers acquisition, delivery and execution. Cleanup has its own bounded calls.

| Situation | What happens |
| --- | --- |
| No create request was issued | The reservation settles at zero. |
| Creation, deletion or the final charge is uncertain | The slot and maximum charge remain reserved. Crosstown never resends create. |
| `xt reconcile RUN` | Checks provider state and settles a confirmed charge once. It never asks to delete a machine. |
| `xt cancel RUN` | Stops a live job or requests cleanup of the recorded machine. It verifies the original provider and resource identity. |
| `xt sweep TARGET` | Retries reconciliation and releases a verified orphan only if it has a recorded ID, its owner has gone and the worker never launched or has confirmed completion. It reports unclaimed machines and leaves them alone. |
| The account, adapter configuration or offer changed | Recovery refuses the changed destination. Restore the original configuration before retrying. |

An already observed command exit survives a lost release reply. Its signed record becomes available after settlement. The provider receipt and SSH worker state are separate. A missing or untrusted reply cannot authorize another run in the same slot.

## When the submitting machine disappears

An image can run the [rental watchdog](rental-watchdog.md) independently of the SSH job. With `watchdog` enabled, the adapter passes a public lease policy into the image at boot. The client requests a signed renewal before transferring files. Use `--need cap:watchdog` to require this on a run. Provider-enforced expiry remains mandatory.

## Trying another size or region

When several sizes or regions meet exactly the same requirements and have the same billing terms, put `fallback_offers = [{ size = "large", region = "west-2" }]` alongside `offer` in the target. Each alternative supplies exactly the same keys. Describe only capabilities common to all variants.

Crosstown checks the primary offer first, then the alternatives in order. The JSON adapter’s `list` reply must include a boolean `available` for the requested offer. For a declarative CLI, set `available = "/can_create"` to the JSON Pointer for the equivalent boolean in its listing. Pass every varying offer field to both `list` and `create`. Pass any region or project needed to scope a resource ID to `delete` as well. The adapter must return the complete inventory for the requested scope, even if that scope has no capacity.

Only an explicit `false` advances to the next offer. A failed listing or missing capacity signal stops selection. If all offers are full, no machine is requested and no minutes are charged. After creation is requested the selection is final, even if the reply is lost. Recovery uses the same offer and refuses a changed configuration. The signed record includes `provider.unavailable_offers` for refusals and `provider.machine.offer_index` for the selection, numbered from zero. With one offer the capacity field is optional. An explicit refusal still prevents creation. Cleanup stays available even if the provider has run out of capacity.

### When a whole provider is full

For a group or `auto` run with multiple eligible targets, Crosstown checks the current winner's offers before committing the slot or spending reservation. Owned workers do not trigger this check. Both machine adapters and [external executors](external-executors.md) support it. The read-only check runs outside the queue lock with a 30-second limit across offers. A successful answer can be reused for up to ten seconds within this ticket. The final inventory check still happens at acquisition.

Only explicit capacity refusals on **every** offer exclude a target for the rest of that request. The remaining targets compete under the same access, placement and spending rules. The signed placement record lists the exclusion in `placement.refused`. A malformed reply, failed privacy check or timeout stops the run. A later loss of capacity during acquisition also stops the attempt. There is no cross-provider replay after a create or submit request. Directly naming one target keeps the original single-provider behaviour.

## JSON interface v1

The [machine protocol schema](machine-protocol.json) covers requests, successful responses, boot configuration and stop receipts. Check identity and ownership against provider state separately.

Use `protocol` for an executable that reads one JSON request on stdin, writes one JSON response to stdout and exits zero. Crosstown starts a process for each operation. The first element of the argument array must be an absolute executable path. Additional arguments are literal. Output is limited to 1 MiB across stdout and stderr. Adapter stderr is kept out of user logs. Calls are limited to 30 seconds or the remaining job deadline, whichever comes first. Cleanup calls have a separate 12-second limit each.

Every request includes `version`, `operation`, `account` and the target's `offer` object. Every response must echo the version, operation and account, and include `"ok": true`. Operations on one machine also carry `name`, `lease`, `id` and `expires_at`. Put the lease ID on the resource as a provider tag. Verify the creator account and tag from provider state before reporting or deleting the resource. Return the verified account, name and lease in each reply. The name is an idempotency key with a random 128-bit suffix. ID starts as null. The expiry is an absolute UTC Unix timestamp in seconds.

```json
{"version":1,"operation":"acquire","account":"team-builds","offer":{"size":"large","region":"west-1"},"name":"xt-0123456789abcdef0123456789abcdef","lease":"261215-132234-ab12cd34","id":null,"expires_at":1893456000}
```

```json
{"version":1,"operation":"acquire","account":"team-builds","ok":true,"name":"xt-0123456789abcdef0123456789abcdef","lease":"261215-132234-ab12cd34","id":"machine-472","expires_at":1893456000}
```

| Operation | Required behaviour |
| --- | --- |
| `list` | Return `machines`, an array of objects with `account`, `lease`, `name`, `id` and optional `address`. Include the full relevant inventory. Duplicate names fail the check. |
| `acquire` | Create at most one machine under this name. Enforce the supplied expiry. Return the immutable ID and echo `expires_at`. |
| `inspect` | Return `state`. Use `pending` while uncertain, `present` with an ID while it exists, or `absent` for terminal proof. Supply `address` once assigned. Lookup by name must work after a lost create reply. |
| `release` | Delete the exact resource identified by account, name, lease tag and ID. Echo its ID. Crosstown then requires `inspect` to report `absent`. Make repeated requests safe. |

An `absent` result must guarantee there can be no late creation under that key. Include the original ID when known. Report `seconds` as an integer number of charged seconds before minute rounding. If omitted, Crosstown uses the entire reservation. Zero is valid only when there is no confirmed creation. Charges beyond the agreed lifetime require investigation and leave the reservation open.

## Declarative CLI

For CLIs with structured JSON, replace the `protocol` line with a nested CLI table. Keep `account`, `env` and `dirty_tree` in the parent table.

```toml
[providers.studio.machine.cli]
create = ["/opt/studio/bin/cloud", "create", "--account", "{account}", "--name", "{name}", "--lease-tag", "{lease}", "--expires-at", "{expires_at}", "--size", "{offer.size}", "--region", "{offer.region}", "--json"]
list = ["/opt/studio/bin/cloud", "list", "--account", "{account}", "--all", "--json"]
delete = ["/opt/studio/bin/cloud", "delete", "--account", "{account}", "--id", "{id}"]
items = "/machines"
created = "/machine"
name = "/name"
account = "/account"
lease = "/lease"
id = "/id"
address = "/network/host"
```

Placeholders occupy one complete argument. Crosstown performs no shell expansion. The CLI gets no stdin. With a watchdog configured, `create` must also accept `{watchdog}` as a single JSON argument. `items` and `created` are JSON Pointers to the machine array and the created object. Each defaults to the document root. The other pointers are relative to one machine. Create must return the name and ID. Listing must include those fields, the creator account and the stored lease tag, and provide an address once assigned.

Crosstown requires the command to accept an expiry during creation. It checks the name and ID before deletion and verifies neither remains in the subsequent list. Without a metered receipt it counts elapsed time from before creation through confirmed deletion. After a lost create reply, only explicit cancellation can recover an ID by matching account, name and lease tag. Crosstown saves the recovered ID and verifies it again before proceeding. Where a CLI listing cannot prove the final charge, recovery waits for expiry and a verified absence, then charges the full reserved duration.

## Choosing a provider interface

Use the machine interface when a provider can give `xtd` a host. For a command-only API, an executor needs separate evidence of submission, command exit, cancellation and the final charge. A transport error alone cannot establish any of them.

Crabbox’s [external provider lifecycle](https://github.com/openclaw/crabbox/blob/3550db65581482844eecc8cb7c7ba1b8c39f9953/internal/providers/external/backend.go#L70-L175) and [resource identity checks](https://github.com/openclaw/crabbox/blob/3550db65581482844eecc8cb7c7ba1b8c39f9953/internal/providers/shared/resource_identity.go) informed the separation of provisioning, SSH readiness and cleanup. Crosstown implements these checks in Rust using its own reservation, worker and receipt formats. The two projects’ adapter protocols are independent.

The current interface tracks one temporary machine per job. Prefer an image with access already configured. If an adapter creates separate disks, network resources or login keys, it must durably track ownership and expiry for each, clean them up independently and withhold the final absence receipt until all are gone. Avoid the declarative CLI for that case.

## Verify an adapter

`cargo test --locked --offline -j 1 --test external` runs both interfaces against [a local fixture](../tests/fake-machine.py) and the native worker through simulated SSH. It exercises the shared connector contract, timeouts, client death, cancellation, conflicting identities, lost replies, spending, and cleanup. No vendor credentials are needed. With the [separate release build](../CONTRIBUTING.md#release-build-and-browser-trials), run `python3 tests/standalone-providers.py` to check both transports, ordered selection, signed receipts and recovery after a lost create reply.

### Evidence for a real provider

Before enabling a vendor, review its terms and run an authorised trial in an isolated account with a disposable repository. Capture the initial inventory and billing period. Use a separate state directory throughout recovery. Keep credentials and raw provider output out of shared evidence.

| Exercise | Evidence to keep |
| --- | --- |
| Run a command with a known exit and fetch a file | Match the file digest, command exit and signed `xt record` to the resource ID in the provider audit log. |
| Interrupt creation, SSH startup, delivery, execution, fetch and release in separate trials | Compare every observed create with a terminal provider receipt. Confirm that a lost reply never caused another command to run. |
| Stop the submitting client entirely | Check the provider-enforced expiry without help from `xt`. On restart, compare `xt reconcile` and `xt sweep TARGET` with the provider inventory. |
| Run a sweep during an active lease and with an unrelated tagged resource | Both resources must survive the sweep. An unproven identity must be reported. |
| Close the trial | Match charges and rounding against the settled provider statement. Verify no pending reservations in `xt usage --json` and no extra machines, disks, keys or network resources compared with the initial inventory. |

A live trial still needs to establish all of this for each vendor. Passing local tests does not remove the included-minutes restriction.
