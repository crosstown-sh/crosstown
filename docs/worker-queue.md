# Sharing an owned worker

Choose a worker queue when different computers send work to the same machine. For a [paired worker](direct-worker.md), follow the direct setup guide. The example below uses SSH. Each computer keeps its local queue for decisions between targets. The worker decides who gets each physical slot. Commands, leases and intercepted moves use the same waiting list.

A [disposable VM](virtual-machines.md#run-on-an-owned-worker) requires this queue. Its ticket appends `"runtime":"vm"` and `"vm_image":"sha256:…"` after `slots` in that order. The worker looks up the fixed shape by digest, reserves the whole shape for the offer and checks it again at launch. All callers sharing the queue must use a compatible worker.

An [offline container target](containers.md#run-on-an-owned-worker) can use the same queue. Its `container.toml` sits beside `queue.toml`. A guest occupies the slot through checkout, execution, removal and staging of requested outputs. Keep using the same work directory for callers sharing a slot limit.

## Set up a trial

Use a **separate, private work directory** on a trusted account. Choose a local filesystem that supports process locks and atomic rename. Use one path for all clients that share those slots. Independent work directories have independent limits. Older helpers can ignore queue policy. Leave a busy installation on its existing path until every caller is ready to change over.

On the worker, create the directory and put `queue.toml` directly inside it. This example uses `/srv/crosstown-trial/queue.toml`.

~~~toml
slots = 3
agent_max_wait = "10m"
reserve = { mem = "2G", disk = "1G" }
~~~

To cap concurrency by class, replace `slots = 3` with `slots = { build = 1, test = 2 }`. The sum is the physical slot count. The time limit controls how long an agent waits before joining the human priority group.

On each caller, configure the same dedicated directory. Target names may differ.

~~~toml
[targets.studio]
kind = "ssh"
host = "builder@studio.example"
work_dir = "/srv/crosstown-trial"
worker_queue = true
slots = 3
tags = ["pool=studio"]
~~~

Set `xtd_path` on the caller to a matching native worker binary if the worker uses another OS or architecture. Crosstown uploads the helper by its hash. There is no additional listening port. A caller can use fewer slots than the worker advertises. Asking for more is refused. Each client may apply additional [resource constraints](../README.md#sharing-the-local-machine).

Run from a disposable repository. Use two separate computers or different `XT_STATE_DIR` values.

~~~sh
xt targets --probe studio
xt run -t studio --need cap:worker_queue -- echo ready
xt lease -t studio --ttl 5m
~~~

The lease holds a real slot. Use `xt exec LEASE_ID -- git status --short` and `xt release LEASE_ID` on the computer that acquired it. During a wait, inspect `xt ps` or `xt logs --placement RUN_ID` on the submitting computer. Look for the worker's reason or the slot offered in `candidates.studio.worker_queue`. In the [workspace](console.md#inspect-a-target), `cap:worker_queue` identifies a target configured for the shared queue. Only an actual queue request confirms the policy on the worker.

## Require a runtime on the worker

To accept only [offline container jobs](containers.md#run-on-an-owned-worker), put this at the top of the worker’s `queue.toml`, before any table headers. Keep the existing slot count and any `[trust]` settings.

~~~toml
minimum_runtime = "container"
~~~

Configure `container.toml` alongside it with the engine and allowed image IDs. Each caller needs `worker_queue = true`, `runtime = "container"`, a matching `image` and `egress = []`. Use matching builds for queued containers. A worker that predates this ticket field refuses the new container ticket. The original host ticket format stays unchanged.

Check the policy locally with `xtd worker status WORK_DIR`. A compatible caller can run `xt targets --probe NAME` to see `worker_queue.minimum_runtime` in the reading. The CLI and workspace show the worker setting separately from the target’s configured minimum. If the two sides cannot agree on a runtime, that target cannot take the job.

* Omitting `minimum_runtime` or setting it to `"host"` keeps host and guest commands available. `"container"` requires an approved offline guest for every job. `"vm"` allows only [approved offline VMs](virtual-machines.md#run-on-an-owned-worker). A worker without a matching `vm.toml`, native VM support and access to KVM refuses that job. Setting a minimum never boots a VM.
* The queue checks the requested runtime at registration and while waiting. When the supervisor takes the slot, it checks the current policy and matches the operation to the ticket. After preparing an image or toolchain it checks the policy and any signed grant again before launch. A guest ticket cannot become a host launch or lease, even if the policy is later relaxed. Every new command in an existing lease must still pass the current policy.
* A restricted [paired worker](direct-worker.md) refuses host commands, intercepted moves, leases, host checkout reads, terminals, forwarding and embedded SSH, including keys on the SSH list. Cancellation, status, lease release and archive cleanup remain available. A policy edit does not stop running commands or close existing streams. [Drain](#drain-a-worker-for-maintenance) before changing an active installation.

This policy governs requests to the native worker. Anyone with SSH shell access or control of the worker account can still run commands outside Crosstown. Use a dedicated account and trusted callers. Containers share a kernel and do not support lending.

## Wait for the owner

To accept new work overnight while a Mac or Linux desktop is idle and plugged in, add these lines at the top level of its `queue.toml`, before any tables. Omit any check you do not need.

~~~toml
on_battery = false
idle_for = "10m"
hours = "19:00-08:00"
~~~

Check that every worker binary using this directory understands `hours` before setting it. Older binaries reject unfamiliar keys in `queue.toml`. The worker uses its own UTC clock. This example opens daily at 19:00 and closes at 08:00 the next day. The worker checks these conditions before offering a slot, when the caller takes it and again after tool or image preparation. A waiting ticket keeps its place. If the owner returns during transfer, the worker can refuse the handoff. A new command inside an existing lease can also be refused. Releasing the lease still works. This policy leaves running commands and open terminals alone. It requires the same trust in other users as the rest of the shared queue.

If the worker refuses the first leased command before confirming checkout, check the reason and wait until the worker is available. If `xt exec` reports `checkout not confirmed`, [save remote edits](../README.md#keeping-a-local-or-ssh-slot) before retrying with `--sync`. Sync replaces the checkout. You can also release the lease.

Run `xtd worker status /srv/crosstown-trial` on the worker or `xt targets --probe studio` on a caller. A blocked machine reports `owner_wait` with a reason. It keeps exact idle times and power-source details private. `xt targets --json` shows no free slots during the wait. Caller reports use the most recent probe, so refresh after changing the policy. See [local admission](../README.md#waiting-for-mains-power-or-an-idle-console) for platform support.

## Relay a wake request

An always-on SSH or paired worker can send a [wake packet](../README.md#waking-an-owned-worker) to another machine on its LAN. Configure the destination on the relay in `queue.toml`. Each key under `[wake]` is the exact target name used by callers. Only listed targets are accepted. Addresses belong here, outside the request.

~~~toml
slots = 2

[wake]
studio = { mac = "02:11:22:33:44:55", broadcast = "192.168.40.255" }
~~~

Keep any existing `[trust]` table. On the client, configure the relay as an owned worker with `worker_queue = true`. In this example the relay is `office` and the destination is `studio`. Give the destination its own shared queue when several computers use its slots.

~~~toml
[targets.office]
kind = "ssh"
host = "builder@office"
work_dir = "/srv/crosstown-relay"
worker_queue = true
auto = false

[targets.studio]
kind = "ssh"
host = "builder@studio"
work_dir = "/srv/crosstown-build"
worker_queue = true
wake = { via = "office", wait = "45s" }
~~~

An unsigned SSH relay relies on its SSH account. A signed destination requires a signed relay. An agent needs both targets in its grant. A signed relay checks the signer against the current roster, verifies the named destination and rejects requests more than 20 seconds from its clock. Keep both clocks in sync. A paired connection also binds the signer to the channel. A relay on hold in this caller's configuration or draining at the worker refuses new wake requests.

The relay never forwards a wake to a further relay. It sends one packet per MAC address per minute across callers, even with separate client states. This does not consume a command slot. A `sent` reply confirms local transmission only. A `shared` reply means a recent request already covered the same machine. The original caller still needs a successful probe of the destination and normal admission there.

## Drain a worker for maintenance

Run these commands **on the worker**, using the absolute directory that contains `queue.toml`. This applies to SSH and paired workers. Use matching helper versions across callers. Older SSH helpers may ignore a drain.

~~~sh
xtd worker drain /srv/crosstown-trial
xtd worker status /srv/crosstown-trial
~~~

Drain closes registration under the same lock the worker uses to accept tickets. Existing tickets keep their places and offers. Running commands continue. An existing lease can still start commands, so release it or let it expire. New tickets are refused on this worker. A multi-target request may still use another eligible destination under its normal spending rules. A caller targeting only this worker gets exit 125. The workspace, menu and `xt targets` report draining after a fresh probe.

Check the JSON response for **`"drained":true`**. A zero exit means the operation succeeded and can still report outstanding work. `waiting` counts registered callers without offers, `offered` lists pending handoffs and `occupied` lists locked slots. Investigate `unresolved` slots on the worker before maintenance. Crosstown could not confirm that their old processes had exited. Status never kills a job.

The drain survives a listener restart. It covers queue admission in this directory. Allow output downloads and any other open connections to finish before stopping the listener. Keep the policy and worker files in place. After maintenance, reopen registration explicitly.

~~~sh
xtd worker resume /srv/crosstown-trial
~~~

## Require signed launches

For an owned SSH machine shared between your enrolled devices, the worker can require a roster signature on every ticket, reservation and command. This adds an admission check to the existing SSH connection. The SSH account still owns the binaries, configuration, checkout and queue. Use a separate account for anyone you would not trust with that access.

1. [Pair the worker and caller](device-trust.md#pair-a-device) and [sync their rosters](device-trust.md#distribute-changes). Run `xt device status` on the worker and check its device key against the caller's list. Use the worker's **device public key**, distinct from the admin key and SSH host key.
2. In the dedicated worker's `queue.toml`, add the table below after the slot settings. Set `state_dir` to the absolute Crosstown state directory containing the worker's private `identity` directory. The worker reads its own pin and public roster from there. Keep the identity outside the checkout.
3. In the caller's `[targets.studio]`, keep `worker_queue = true` and add `worker_device = "…"` with the full 64-character lowercase public key. Use the same target name on both ends. Try `xt run -t studio --need cap:signed_worker -- echo ready`. A missing policy or key, or an older helper, stops admission on that target.

~~~toml
[trust]
state_dir = "/home/builder/.local/state/crosstown"
target = "studio"
allow_agents = false
~~~

`allow_agents` defaults to false. Set it to true to admit signed agent grants for this target. An agent must have a live issuer and an unexpired grant that matches on both sides. A signed agent always joins with agent priority. The worker also accepts current member devices. It cannot determine whether a user acting under a device key is running an automated tool. Credentials and the calling account need the same protection as SSH access.

The worker reads the latest roster it holds at registration, while waiting and again at pickup. Removing a member, changing an agent grant or disabling agent access prevents further launches under the old authorisation. An idle lease keeps its slot until release or expiry. A command already running continues under its existing supervisor. Membership changes require the admin signature. A queue ticket alone cannot change membership.

### Automatic roster sync

On SSH targets, when a member probes a signed worker, joins its queue or starts another command on a lease, Crosstown checks the worker's roster before proceeding. It uses SSH and the existing worker directory. It opens no listener. To send an urgent revocation immediately, run `xt targets --probe studio` as a member with the updated roster. Check `worker_queue.roster_revision` in the response against `xt device status --json`. Each revision is a decimal string. [Check target](console.md#check-a-target) in `xt ui --probes` performs the same member check.

- Matching signed rosters need only a fingerprint comparison. This skips unlocking the keychains for the comparison itself. Launch signatures still need the caller's key.
- On a difference, both devices need their keychains. The client checks the worker's pinned public key over TLS inside SSH. The caller signs a member request on this channel. The newer admin-signed roster travels to the older device. Its public grant details include secret names. Secret values and private keys stay on their devices.
- A revoked device cannot retrieve a correction. A conflicting revision, an unavailable keychain or a busy roster writer stops this attempt. Check the devices before retrying. A lost connection can leave a newer revision installed on one side. A new member probe can confirm the result without submitting a command.
- A caller using `XT_KEY` or a delegated agent session cannot exchange rosters. The worker uses its own latest list for these requests. A worker used only by agents needs a member probe, [direct sync or import](device-trust.md#distribute-changes) after a grant changes. A disconnected worker can keep accepting an old grant until it learns of the change or the grant expires.

A failed roster check or unreadable queue policy rules out that target for the attempt. If no eligible target remains, the command exits with status 125 before checkout. The native helper returns status 78 on a capacity or software probe when it cannot read the worker queue, policy or identity. Check these files on the worker and probe again.

The SSH helper accepts `xtd 1 roster WORK TARGET FINGERPRINT`. It reads the identity directory from the worker policy. The fingerprint is SHA-256 over compact JSON `["crosstown/worker-roster/v1", admin, worker_device, roster_signature]`. The helper sends `=` for a match, or `+` followed by the [pinned peer protocol](peer-protocol.json) on the same pipes. Only the member `sync` operation is available here. Its signed session field is the compact JSON string encoding `["crosstown/worker-sync/v1", tls_exporter, work_dir, target]`. This keeps a request specific to one channel and one configured destination. Roster exchange never consumes a queue offer.

### What the worker checks

- `xtd 1 queue-signed WORK` sends a fresh 128-bit random turn. The client signs the ticket including that turn. The signature is scoped to the admin key, worker device, target, caller, current grant and worker directory. The worker refuses an unsigned ticket, another connection's turn or a change to the signed scheduling fields.
- A separate signature binds the command to its operation, workspace, slot, run ID and the SHA-256 digest of the exact request bytes. The bytes include the commit, setup, command, environment, timeout and the turn or lease ID. The worker verifies the same signer when consuming the offer. It stores no command text or environment in the queue.
- A reservation signature covers the turn, lease ID, workspace, slot, TTL and idle timeout. Every leased command requires the original signer and an unused run ID. A detached agent session sends the command digest back to the initiating client over private startup pipes. That client signs the terminal launch once and keeps the agent key.
- SSH continues to authenticate Git transfer, probes, terminal streams, artifact reads, cancellation and release. Keep SSH host verification enabled. This mode provides no isolation from someone who controls the SSH account and does not enable execution on the peer listener.

### Signature format

The [wire trial](../tests/standalone-queue.mjs) signs messages independently of the Rust client. The worker checks Ed25519 signatures over compact UTF-8 JSON. All hashes, signatures and public keys use lowercase hexadecimal.

1. Compute `scope` as SHA-256 of the JSON array `[admin, worker_device, target_name, signer, grant]`. A member device uses `null` for the grant. For an agent, serialise the grant fields in order as `period` (omit for lifetime), `name`, `key`, `issuer`, `expires`, `targets`, `secrets` and `budget_usd_micros`. Keep the original order of both lists.
2. Sign the JSON array `["crosstown/worker/v1", scope, work_dir, operation]`. The absolute directory string must match on both sides.
3. Use the operation and framing below. Byte counts exclude line terminators. Encode slot numbers and microsecond durations as unsigned JSON integers.

| Action | Operation | Where the signature travels |
|---|---|---|
| Join | `["queue", request]` | One [SignedTicket](worker-queue.json) line including the caller's public key. Serialise the request in schema property order, using `null` for absent cache key or peak. After `slots` append `"runtime":"container"` for a container or `"runtime":"vm"` followed by `vm_image` for a VM. Omit both fields for host work and reservations. |
| Relay a wake | `["wake", destination_target, unix_seconds]` | After the destination, pass the timestamp, signer and signature as separate arguments. |
| Reserve | `["reserve", workspace, slot, lease_id, ttl_us, idle_us, turn]` | Last argument after the turn. |
| Reserve while connected | `["reserve-live", workspace, slot, lease_id, ttl_us, idle_us, turn]` | Last argument after the turn. Keep the grant stream open. |
| Start | `[mode, workspace, slot, run_id, sha256_body]` | The ASCII prefix `signed-v1 `, signature and newline before the ordinary JSON body and terminating NUL. Use `run`, `run-container`, `run-vm`, `offer` or `terminal` as the mode. Hash just the body bytes. |

For [foreground leases and watch runs](../README.md#tie-a-lease-to-a-running-client), `xtd` replies with `held LEASE_ID` and a newline. Every two seconds the client sends one byte (`0x01`) and waits for the same byte back before sending another. Only the original connection can renew. The worker checks for EOF and a ten-second gap even while another channel runs a command. It retires the ID and lets the supervisor stop the command before freeing the slot. An older worker that lacks `reserve-live` cannot grant this lease. Install matching versions on both ends.

## Reading a shared queue

Run `xt targets --probe studio` to refresh the reading. The CLI, browser, tray and MCP list count a slot as free when both the client and worker report it free. A worker may be holding a slot for another computer during checkout. An amber segment means the slot has been offered. A striped segment means the worker's availability is unknown. Without a fresh sample the client excludes these slots from its total. Opening the console alone never initiates SSH.

The worker publishes the number waiting and the offered slot numbers. Signed workers also report their roster revision. The figures cover all callers in this directory. A client configured for fewer slots sees the full queue count but only its own slots in the capacity bar. The queue does not share other callers' commands or their ticket identifiers.

## What happens on the worker

- The worker records arrivals in order using its own clock. People and promoted agents go first. A request that cannot fit leaves room for later requests that can.
- A slot offered to one caller stays reserved while the caller takes its own slot lock and prepares the checkout. The supervisor or lease keeper must take the physical slot lock and consume the matching offer before starting work. An offer is specific to a run or lease ID, workspace and slot.
- The worker budgets class limits, memory, CPU and disk across clients, including outstanding offers. A lease keeps its resource claim between commands. A command on the lease also counts against its class. Client estimates come from each caller's own run history.
- A waiting process holds a private connection open. Cancellation or a dropped connection withdraws an unused offer. A dead handler loses its file lock and the next queue transaction clears its record. Waiting clients send heartbeats. After 30 seconds without input the worker withdraws a waiting request. During checkout a ready offer allows five minutes for handoff. The worker never starts a command on its own.
- The [queue messages](worker-queue.json) carry scheduling details. They exclude command text, environment values, source contents and credentials. Private scheduling state is in `run/worker-queue.json` under the work directory. Let the worker manage these files.

## Scope

This mode is for trusted callers sharing an owned SSH account. The account can already run arbitrary commands. The worker relies on those callers for classification and estimates. Unsigned queues also rely on them for agent markers. Keep separate trust domains on separate accounts. This mode does not enable lending or allow a paired device to execute work over the read-only peer connection.

Callers without `worker_queue` keep their existing scheduling behaviour on ordinary SSH directories. A new helper refuses an unqueued checkout on a directory with `queue.toml`. Keep policy stable while work is live. To stop using a trial, drain its jobs and leases, then switch callers back to their original target. Leave the old helpers available for recovery.
