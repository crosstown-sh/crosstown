# Run on a paired worker

Use this for machines you own on a private network. One foreground `xtd` listener accepts jobs for one named target. Each caller checks the listener’s public key. The listener checks the caller’s public key, signed membership and local worker policy. The same [queue](worker-queue.md) coordinates work from multiple computers.

**An allowed key grants code execution as the worker account.** Use a dedicated non-root account with only the data, credentials and network access the jobs should have. Everyone using this worker can affect other jobs and read files accessible to that account. An agent grant limits which target accepts the key. It cannot sandbox shell commands. Keep untrusted clients and repositories off this worker.

For disposable Linux jobs, follow the [worker container guide](containers.md#run-on-an-owned-worker) after pairing. Each guest runs offline in an image approved on the worker. [Require a container](worker-queue.md#require-a-runtime-on-the-worker) in the worker’s queue policy to close host execution and interactive channels to every caller. Keep the same trust requirements for callers.

For a Linux x86-64 worker that must start before a desktop login, see the [systemd worker preview](installed-worker.md). That service uses the private relay and requires an offline VM. The instructions below are for a foreground listener.

## Prepare the worker

1. Install matching standalone builds on both machines. Use a private state directory and [pair the devices](device-trust.md). Run `xt device status` on each machine and compare the signed roster and public keys.
2. Choose a new private directory owned by the worker account, mode 0700. Leave any existing SSH worker or active jobs on their current path. Install Git, Bash and the tools your workload needs. The listener uses the worker’s PATH.
3. Put `queue.toml` in that directory. Set `state_dir` to the absolute directory containing the worker's `identity` directory. It must match the listener’s `XT_STATE_DIR`. Pick the same target name on all clients.

~~~toml
slots = 2
[trust]
state_dir = "/home/builder/.local/state/crosstown"
target = "studio"
allow_agents = false
~~~

Start the listener on a specific private address assigned to this machine. Replace `CALLER_PUBLIC_KEY` with the calling device’s full public key. Repeat `--allow-key` for additional callers. Use a free port or specify port zero and read the assigned port from stdout.

~~~sh
XT_STATE_DIR=/home/builder/.local/state/crosstown \
  xtd peer --listen 192.168.1.23:45000 \
  --worker-dir /home/builder/xt-studio \
  --allow-key CALLER_PUBLIC_KEY
~~~

To permit a trusted agent, set `allow_agents = true` and explicitly list its **public** signing key in another `--allow-key`. The agent must also have a current grant for `studio`. Never paste an `XT_KEY` credential into these settings. A grant alone cannot enable the worker. The ordinary `xtd peer` and `xtd peer --target` modes accept no jobs.

## Connect a caller

In `xt ui --connections`, choose **+ Add target**, then the **Paired worker** card under **Advanced**. Select the paired device, compare its full key with the listener output, and enter the private address, target name, worker directory and slot count. Add labels describing the machine, such as `pool=green`. Review the destination before saving. A roster change invalidates the review.

From the CLI, substitute the **worker’s** public key this time. Remove `--dry-run` after checking the preview. Setup reads the local signed roster and makes no connection.

~~~sh
xt add studio --direct 192.168.1.23:45000 --worker-device WORKER_PUBLIC_KEY \
  --work-dir /home/builder/xt-studio --slots 2 --tag pool=green --dry-run
~~~

The equivalent entry in `targets.toml` is

~~~toml
[targets.studio]
kind = "xtd"
host = "192.168.1.23:45000"
worker_device = "WORKER_PUBLIC_KEY"
worker_queue = true
work_dir = "/home/builder/xt-studio"
slots = 2
tags = ["pool=green"]
auto = false
~~~

Run the first check as a member. It can ask for keychain access and synchronise the signed roster. An agent uses its own key for the admission checks on a run. A stale agent needs a member to distribute the latest roster.

~~~sh
xt targets --probe studio
xt run -t studio --no-source -- uname -sm
xt run -t studio --need cap:direct --need pool=green -- 'git status --short'
~~~

The `uname` check uses a [worker directory](../README.md#running-without-source-transfer) without sending a Git pack. A detached agent terminal in this mode gets a permit with `commit` set to `none`. That permit cannot ask for a Git base or send a pack.

The client supports Git and Jujutsu snapshots, ordinary runs, output collection, test results, and leases with repeated `xt exec` commands. The direct connector advertises `cap:direct` and `cap:signed_worker`. Use `xt exec LEASE_ID --tty -- bash -i` for a foreground interactive command. The worker checks the launch signer again on keyboard, transcript and acknowledgement channels. The listener never accepts SSH options or uploads an executable.

## Find a worker on the LAN

Use discovery when a paired worker changes addresses or starts on a new port. It requires a shared private IPv4 subnet with multicast enabled. Existing configurations send no discovery traffic.

Start the worker with `--discover` on the private interface where it accepts jobs. Replace the address, key and directories with your own. Port zero lets the OS choose the TCP port.

~~~sh
XT_STATE_DIR=/home/builder/.local/state/crosstown \
  xtd peer --listen 192.168.1.23:0 --discover \
  --worker-dir /home/builder/xt-studio --allow-key CALLER_PUBLIC_KEY
~~~

On each client, use the name from the worker’s `queue.toml` and its pinned public key. On the **Paired worker** card, choose **Find this worker on the LAN** under **First connection** and [review the worker key](images/paired-discovery-phone.png). Or run the following, removing `--dry-run` after review.

~~~sh
xt add studio --direct discover --worker-device WORKER_PUBLIC_KEY \
  --work-dir /home/builder/xt-studio --slots 2 --dry-run
xt targets --probe studio
xt run -t studio --need cap:direct --no-source -- uname -sm
~~~

The client looks up that one worker before each connection. If the worker gets a new IP address, restart its listener with the new address. Client configurations stay the same. Discovery cannot move an open connection. Use `xt targets --probe` to check a fresh connection. Saving the target alone sends no packets.

- `host = "discover"` tries up to 16 active, private IPv4 addresses on multicast interfaces, excluding loopback and point-to-point links. To restrict lookup, use the **client’s** own interface address, for example `host = "discover://192.168.1.52"`. Use `discover://127.0.0.1` for a loopback listener on the same machine.
- For a tailnet address first, followed by discovery and a private relay, use `host = "100.70.1.10:45000"` and `fallbacks = ["discover", "relay://192.168.1.42:45000"]`. Discovery can appear once. It has up to 420 ms within the current address’s connection budget. If no valid answer arrives, the client can try the next address.
- `cap:lan_discovery` means the target has a discovery route. Require `cap:direct` as well to exclude all relay configurations. Check `record.execution.discovered` for `true` when discovery actually supplied the launch address.
- Queries go to `239.255.88.84` on UDP port `45884` with a hop limit of one. The worker replies by unicast. The client checks the fresh challenge, target, source address and worker signature before connecting. TLS, roster and job authorisation still apply. See the [privacy limits](threat-model.md). If multicast is unavailable, use a fixed address or private relay.

## Try direct addresses before a relay

An office worker might be reachable through the tailnet or the LAN while you’re at your desk, and only through a [private relay](#use-a-private-relay) from another site. Keep one target, worker directory, device key and queue. Adding separate targets for each address could count the same slots twice.

Start the relay as described below. To offer both connections, run one worker with both flags. It shares its connection limits and worker policy across the two paths. Leave off `--relay` if all the addresses are direct.

~~~sh
XT_STATE_DIR=/home/builder/.local/state/crosstown \
  xtd peer --listen 192.168.1.23:45000 --relay 192.168.1.42:45000 \
  --worker-dir /home/builder/xt-studio --allow-key CALLER_PUBLIC_KEY
~~~

On the caller, give `xt add` the preferred address and repeat `--fallback` for each additional address. Use the worker’s reachable private address for a direct connection and the relay’s address with `relay://` for a relay. For instance, if the worker listens on the LAN address above, use

~~~sh
xt add studio --direct 192.168.1.23:45000 --fallback relay://192.168.1.42:45000 \
  --worker-device WORKER_PUBLIC_KEY --work-dir /home/builder/xt-studio --slots 2 --dry-run
~~~

On the **Paired worker** card, enter additional addresses in **Fallbacks** separated by commas. Compare the [complete ordered list and worker key](images/paired-fallbacks-phone.png) before saving. Run [Check target](images/paired-fallbacks.png) to review the addresses and verify connectivity. For an existing target in `targets.toml`, these are the two relevant lines.

~~~toml
host = "192.168.1.23:45000"
fallbacks = ["relay://192.168.1.42:45000"]
~~~

- List at most three additional private addresses. Use each address once. If the worker is also reachable through a tailnet, put that address first. Each direct address must already reach a listener for the same worker. At most one relay can appear and it goes last.
- A new connection starts at the first address. Each non-final address gets up to 650 ms for lookup and TCP connection within the overall 12-second peer deadline. A refusal to connect, timeout or unreachable network lets the client try the next address. Once TCP connects, a failed TLS check, refused request or interrupted stream ends that attempt. There is no automatic replay of an accepted command.
- Queue, launch, status, cancellation and archive collection use separate connections. If the network changes, a later connection can take another path. An open stream cannot move. The [archive limit](#use-a-private-relay) applies whenever the archive itself crosses the relay. Drain work and leases before editing the list. Recovery checks the original destination including address order.

| Target configuration | Capability |
|---|---|
| One or more direct addresses only | `cap:direct` |
| Relay only | `cap:relay` |
| Direct first with a relay available | `cap:relay_fallback` |

All three offer `cap:signed_worker`. Require that capability if either path is acceptable. A request requiring `cap:direct` excludes configurations that could use a relay.

For a multi-address or discovery target, `xt record RUN` shows the authenticated launch connection in `record.execution.transport` and its position in `record.execution.route_index`. Zero means `host`, one means the first fallback. The record omits the address values. If the launch channel was never confirmed the transport stays `unconfirmed`. A later status check does not change the launch path.

## Use a private relay

Choose this path if the worker cannot accept inbound connections and both machines can reach a third computer on a private network or tailnet. Only that computer needs a listening port. The worker and caller each open outbound connections. Use the following steps for a relay-only worker, or [combine direct addresses with a relay](#try-direct-addresses-before-a-relay). Both require a reachable private relay. Public relays and automatic NAT traversal remain open.

Use matching builds. First [prepare the worker](#prepare-the-worker) through the `queue.toml` step. Check the full worker and caller public keys on the paired machines. Keep existing jobs on their original path. For an initial trial use a separate worker directory, queue policy and client configuration.

On the relay computer, bind its specific private address. Replace `WORKER_PUBLIC_KEY` with the worker’s public device key. Use the client source IP the relay will actually see. Repeat `--allow-from` for each additional client. Run one foreground process per worker on a separate port.

~~~sh
xtd relay --listen 192.168.1.42:45000 \
  --worker-device WORKER_PUBLIC_KEY --allow-from 192.168.1.10
~~~

On the worker, use `--relay` in place of `--listen`. The worker still decides who may run commands. It needs a dedicated account and the same signed policy and explicit key list as a direct listener.

~~~sh
XT_STATE_DIR=/home/builder/.local/state/crosstown \
  xtd peer --relay 192.168.1.42:45000 \
  --worker-dir /home/builder/xt-studio --allow-key CALLER_PUBLIC_KEY
~~~

On the caller, set `host = "relay://192.168.1.42:45000"` in the [paired target](#connect-a-caller), enter that address on the **Paired worker** card, or use the CLI. Compare the worker key independently before saving. Remove `--dry-run` to add the target.

~~~sh
xt add studio --direct relay://192.168.1.42:45000 --worker-device WORKER_PUBLIC_KEY \
  --work-dir /home/builder/xt-studio --slots 2 --dry-run
xt targets --probe studio
xt run -t studio --need cap:relay --no-source -- uname -sm
~~~

`cap:relay` selects relayed targets. `cap:direct` selects direct connections. Both advertise `cap:signed_worker`. In `xt record RUN` check `record.execution.transport` and `record.provider.worker_device`. The relay prints cumulative encrypted byte counts in each direction to stderr when they change, at most once every ten seconds and at shutdown. It keeps no history. Use `xt targets --probe` to confirm the path to the worker. The startup line alone only identifies the configured address and key.

**Each returned archive has an 8 MiB limit.** The worker stages each fetch, declared output, guest file or result archive in a temporary file and checks its size before sending any bytes. The limit applies to the complete encoded archive, including headers. Use a direct connection for larger fetches. For large named artifacts, configure an [artifact store](artifact-stores.md) in advance with `threshold_bytes = 0`. The worker sends those files straight to the bucket. The results manifest still travels through the relay. A failed ordinary `--fetch` prints a warning and preserves the command exit status. Check the files before relying on them. Source packs, logs and interactive streams are separate from this limit.

Stop accepting new jobs and drain existing ones before stopping the relay. A lost relay connection interrupts active streams. The worker renews idle connections automatically. It never replays a matched stream. Check the run and lease status before manually repeating a command.

### Relay protocol

Each outbound worker socket opens with `XTW1`. The relay returns 32 fresh random bytes. The worker signs the ASCII domain `crosstown/relay-worker/v1`, a zero byte and the challenge with its device key and returns the 64-byte Ed25519 signature. The relay checks the configured public key. The worker keeps four spare sockets, rotating unused ones after 45 seconds and backing off on connection failures.

A caller sends `XTC1` and the 32 raw bytes of the intended worker key. Only an allowed private source requesting that key can wait for a socket. Pending callers expire after four seconds. The relay signals a match with one ASCII `+` to the worker, waits for a `+` back, then sends `+` to the caller. Both endpoints now use the ordinary [pinned peer exchange](#channel-protocol) over that same socket. No caller can supply an arbitrary destination. An idle direction closes after 45 seconds.

## Read worker traffic

If a worker keeps using the relay at your desk, run `xt targets` and compare the direct and relay rows. Each shows connections, launch channels and encrypted bytes sent and received from this client since the start of the UTC month. The [workspace](console.md) shows the same readings under **Traffic**. A missing row means there is no reading for that path.

- `xt targets --json` includes `traffic` for the current target name and pinned worker key. Replacing the worker starts a fresh reading on the machine card.
- `xt usage --month YYYY-MM` groups the selected month by target name, including any previous key. In `xt usage --json`, look for `traffic`, the target name and then `direct` or `relay`. Each route has `connections`, `launch_channels`, `sent_bytes` and `received_bytes`.
- A launch channel carries a request to start a command or terminal. It can fail before a process starts. Use the signed run record to confirm the launch route for a particular command. A later file transfer can use a different route.

Each authenticated worker connection counts separately, including its TLS handshake, probes, queue checks, logs and file transfers. Discovery packets, failed TLS exchanges, relay matching and ordinary SSH targets are outside these totals. The relay itself sees connections from other clients too.

Active streams save deltas during traffic about every five seconds and on close. An interrupted client or an unavailable counter file can leave a gap. Commands and spending decisions are independent of these readings.

## Keep a terminal running

Use a matching build on both ends. From the repository on the calling machine, start a named shell, then attach to it. The optional mapping makes a service on the worker’s loopback port 3000 reachable on your local loopback port 8080.

~~~sh
xt session -t studio --name dev --detach --ttl 2h --port 8080:3000
xt attach dev
~~~

Press Ctrl-] to disconnect the keyboard. Use `xt sessions` and `xt attach dev` from the same machine and state directory to return. An agent must use its original key. Start any dev server inside the shell. Only forward ports you intend to expose to other local processes. Exit the shell or use `xt release LEASE_ID` to close the session and its ports.

The background client follows the transcript by byte offset. A broken output connection can resume without launching a second command. Keyboard input is never replayed. If the background client itself is lost, inspect the run and reconcile the lease. Set `sessions = false` on the calling target to remove `cap:sessions`, `cap:ports`, `cap:shared_sessions` and `cap:ssh_endpoint`. The target can still accept foreground `xt exec --tty` commands.

[Drain the worker](worker-queue.md#drain-a-worker-for-maintenance) and release leases before stopping the listener with Ctrl-C or changing its address, key, policy or executable. If a connection breaks, inspect the run with `xt ps --all` and use `xt cancel RUN_ID` to stop an orphaned command. Use `xt reconcile LEASE_ID` for an unresolved lease. Restore the original destination and binary if necessary. A missing reply alone cannot establish that a command never ran. Revoking a key blocks future access once the signed revision reaches the worker. Check any commands already running separately.

## Share a terminal with another device

Use this when you need to pick up an interactive command from a different computer. Both callers need the same named direct worker, a current signed roster and explicit access on that worker. Verify the other computer’s full **device public key** with `xt device status`. The listener must already allow that key with `--allow-key`. Only grant worker access to people you trust with the account. An invitation gives the recipient the terminal’s recent output and the ability to type commands as the worker user.

On the original machine, start a session and copy its lease ID.

~~~sh
xt session -t studio --detach --name debug --ttl 2h --share DEVICE_PUBLIC_KEY -- bash -i
~~~

Use `--share` once per device, up to 32. The keys are part of the signed launch. The recipient must be a roster device. Never pass an agent credential here. Omit `--share` for a private session. An agent can invite a member to its own terminal without giving the member its agent key. A device running with `XT_KEY` acts as that agent. Use a member shell to accept an invitation to the device.

On the second computer, use the direct worker name and the lease ID.

~~~sh
xt sessions -t studio --json
xt attach -t studio LEASE_ID
~~~

The list returns only accessible live sessions, with their lease ID, run ID and slot. Names belong to the originating client. The original signer can also use this direct path. It needs no local checkout, lease file or copy of the first machine’s state. Only one keyboard can attach at a time. Use Ctrl-] to give it up, or exit the program to end the session. A lost connection leaves the program running. Verify input before typing it again.

For an interactive `xt attach -t` the worker reconstructs the shell and alternate screen using its own record of window changes, including those from other invited keyboards. It sends the reconstructed screens, then live output. It omits scrollback from that view. For pipes and `TERM=dumb` it supplies up to the last MiB of transcript followed by live output. Both paths can show private information from before you attached. The original client can be offline during the handoff. When it reconnects it can collect the transcript and settle the lease. Its loopback listeners and accounting remain on that client. The invitation grants no forwarding or cleanup rights. The browser can [invite a device](local-submission.md#in-the-browser). Use the CLI for direct attachment from the other computer.

When you return with `xt attach NAME` on the original computer, Crosstown checks for window changes made by invited keyboards. It waits up to 20 seconds for the local transcript to reach the position reported by the worker. If the connection fails before that point, check the session and reconnect. No input is sent during this check. A session opened with an older helper can still use the original client’s own size history.

End the session to remove all invitations. To revoke a device across the team, distribute the signed revocation to the worker. A direct attachment checks the owner’s grant and recipient’s access again during use. Revoking the recipient disconnects it while the session can continue for its owner.

## Connect with OpenSSH

Use a direct worker with `cap:ssh_endpoint`. The capability means the connector supports SSH. The worker still needs to allow the caller. No separate SSH port, system sshd or macOS Remote Login is needed. The client runs `xt proxy %h` over the existing paired connection.

**SSH gives the caller an interactive shell, file access and access to loopback services as the worker account.** Commands in an SSH connection have no individual run records or output checks. Use `xt run` or `xt exec` when those matter. Only enable SSH for keys trusted with the entire account.

Add the caller’s public key to `queue.toml` above `[trust]`, alongside `slots`. Keep the listener’s `--allow-key`, the signed roster and the existing trust policy. An empty or omitted list disables SSH. A terminal invitation alone cannot enable SSH.

~~~toml
ssh_keys = ["CALLER_PUBLIC_KEY"]
~~~

On the calling machine, preview the change from a member shell. Install it with the same stable `xt` executable you intend to keep using.

~~~sh
xt setup ssh --print
xt setup ssh
ssh studio.xt
scp report.txt studio.xt:report.txt
rsync -a studio.xt:reports/ ./reports/
~~~

Setup prepends a marked `Host *.xt` block in `~/.ssh/config`. Use `--config PATH` for a separate file and `ssh -F PATH` to use it. `xt setup ssh --uninstall` removes the unchanged block. Check existing rules for overlapping aliases first. The generated block keeps SSH host pins in `~/.ssh/crosstown_known_hosts`. The worker creates a private Ed25519 key in `run/ssh-host-key` on first use. Verify the device identity and any worker rebuild before replacing a changed pin.

Each new `studio.xt` connection queues for one slot and opens in the worker account’s home directory. It does not upload the local directory. The connection releases the slot on exit. Its hard limit is eight hours or the remaining lifetime of an agent grant, whichever is shorter. If an editor opens multiple connections on a small worker, use a single lease address.

To work in a project checkout, first run `xt exec` on a lease or start a detached session. Replace `LEASE_ID` with the full ID starting with `l-`.

~~~sh
xt session -t studio --detach --ttl 2h -- bash -i
ssh LEASE_ID.studio.xt pwd
~~~

A lease address reuses the existing reservation. A fresh unstaged lease starts in the worker home. A staged lease opens at the checkout root. The original lease deadlines still apply. An invited member with independent SSH permission can open the live session’s checkout. Closing SSH leaves the original session running. Use `xt attach` for its keyboard and transcript. Close editor connections before changing an ordinary lease with `xt exec --sync`.

The endpoint supports shell commands, a PTY, SFTP through the host’s OpenSSH `sftp-server`, and TCP forwarding to `localhost`, `127.0.0.1` or `::1` on the worker. Install `rsync` at both ends to use it. Usernames cannot switch OS accounts. Client environment, X11, forwarded authentication agents and reverse tunnels are unsupported. To withdraw SSH access, remove the public key from `ssh_keys`. The endpoint checks the worker’s current roster, key list and lease during the connection. This does not undo earlier changes to the account.

## Channel protocol

A target with [tools on demand](toolchains.md) uses `managed-inventory` in place of `inventory`. It accepts the same optional list of tool names. The signed launch carries a selection of tool names, versions and digests. The worker checks the selection against its own catalogue at execution, including on a lease. Tool sources stay on the worker.

Each operation starts with the [pinned peer exchange](device-trust.md#paired-connection-protocol). The [request schema](peer-protocol.json) defines `op = worker` with a target, helper SHA-256 digest and argument vector. Only the version check, capacity, inventory, image check and signed queue can omit the digest. The listener checks the operation against its fixed root and policy. It starts the local helper without a shell command parser. Queue tickets, reservations and commands require their own [worker signatures](worker-queue.md#require-signed-launches) from the original caller. A detached agent session can delegate [transport for that session](device-trust.md#direct-terminals) to the background client. The agent still signs the launch.

The `ssh` and `ssh-once` operations take the fixed worker directory and a lease ID. Both require the pinned helper digest and an original caller credential. `ssh-once` is for a temporary, unstaged reservation owned by the caller. The worker retires that ID on disconnect. `ssh` leaves a pre-existing lease or session in place. A killed proxy leaves an interrupted reservation visible to the local recovery scan. Use `xt release LEASE_ID` as its owner or `xt reconcile LEASE_ID` as a member if the worker had already accepted the request.

A `current` reply has no capacity body for this operation. The client verifies the revision and signature and sends the three ASCII bytes `XT1` to open the stream. A `refresh` permits a member to correct its roster and make a fresh request before that point. There is no automatic command replay after confirmation.

Each round has one request and one response. All numbers are unsigned 32-bit big-endian integers.

| Sender | Wire order |
|---|---|
| Client | Input length and bytes. Zero polls for output. 4294967295 closes stdin and carries no bytes. |
| Worker | Status, input credit, stdout length and bytes, stderr length and bytes. |

Status 256 means running. A final status from 0 through 255 includes the last output. Each block holds at most 65,536 bytes. Credit starts at one. With zero credit, the client can poll or signal EOF while the worker drains pending input and both output pipes. The handshake deadline is 12 seconds. Stream I/O uses a rolling 30-second deadline. The listener bounds simultaneous handshakes at 16, queue channels at 64 and forwarded connections at 32 across the listener and total connections at 128.

For `sessions ROOT`, stdout contains one JSON object with `version = 1` and `sessions`. For `attach ROOT LEASE_ID`, the worker takes the same keyboard lock as `keys` and confirms access with two zero bytes. Stdin then carries the [terminal input frames](device-trust.md#local-terminals). Stdout uses unsigned 16-bit big-endian headers. Lengths 1 through 16384 precede that many transcript bytes. Header 65535 confirms detach after the PTY has accepted preceding input. Header 65534 carries one more byte with the program’s exit code from the worker receipt. An interrupted frame or missing confirmation is an error. The client never repeats keyboard input. The listing and attachment operations reject delegated transport keys.

A paired worker can advertise `view-v1` in the terminal launch acknowledgement (`ready RUN view-v1`). The owner records that capability for the run. On reattachment it opens `keys-view ROOT WORKSPACE SLOT RUN` with the pinned helper and original identity. The worker takes the shared keyboard lock, waits for the terminal owner to drain the previous channel and sends the following fields in order. The local transcript continues over the independent `follow` channel.

| Field | Encoding |
|---|---|
| Version | Four ASCII bytes `XTS1` |
| Transcript length | Unsigned 64-bit big-endian byte count |
| Number of changes | Unsigned 32-bit big-endian count up to 65,536. The value 4,294,967,295 means history is unavailable. |
| Each window change | Unsigned big-endian byte offset (64 bits), rows (16 bits) and columns (16 bits) |

Offsets must be nondecreasing and within the reported length. Preserve all changes at the same offset in order. Wait for the transcript to reach the reported length before publishing a replacement history and sending keyboard input. When the history is unavailable, retain the local copy. The keyboard frames and final detach confirmation then match `keys`. The operation rejects delegated transport keys and invited signers. Clients with a legacy launch acknowledgement use `keys`.

For interactive `restore ROOT LEASE_ID ROWS COLS` the dimensions are canonical decimal numbers from 1 to 200 rows and 1 to 500 columns. The same signer, invitation, keyboard lock and membership checks apply. The initial two zero bytes precede framed screen output. Header 65533 ends the reconstructed screen. Wait for that header before sending any input or resizes. Live output, detach and exit use the same frames as `attach`. This operation also rejects delegated transport keys.

For a [disposable offline VM](virtual-machines.md#run-on-an-owned-worker), `vm-check WORK IMAGE` returns the approved digest, engine name, CPU count, MiB and disk bytes. A signed queue ticket selects the digest. The pinned `run-vm` operation includes the full offer in `vm`. The worker checks it against the ticket under the slot lock and rechecks local policy before boot and transfer. The guest uses the same archive and acknowledgement operations as an offline container.

For an [offline guest](containers.md#run-on-an-owned-worker), `container-check WORK IMAGE` returns a JSON object with `image`, `arch`, `offline` and an opaque engine fingerprint in `destination`. For a target that opts into [approved downloads](containers.md#approved-image-downloads), `container-plan WORK IMAGE` also returns `plan` with the manifest digest, policy fingerprint and cache status. Neither operation downloads an image. The client includes that object as `guest` and any fetch patterns as `fetch` in the signed request for `run-container WORK WORKSPACE SLOT RUN`. The worker checks the exact guest settings again. Only the cache status may change between probe and admission. A missing image can be fetched under the slot lock using the approved plan. The caller cannot choose a registry address. `guest-files` and `guest-files-ack` use the same four arguments to read and acknowledge the run’s staged ZIP. These channels require the pinned helper and never accept delegated terminal keys.

Snapshot delivery uses a Git pack over a separate authenticated channel. The worker validates the pack, checks the requested commit and pins it under a run-specific ref before checkout. The client sends a parentless snapshot. It asks for the last successful checkout with `base`. If that exact commit exists locally, Git omits objects already in that tree. A cold worker or a base missing on this client needs the entire snapshot. The client records the worker key and helper digest for recovery.
