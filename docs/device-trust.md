# Standalone device trust

The local admission service checks the UID and PID on each Unix socket. The same OS account remains the trust boundary. By default each connection has a fresh signing key. On an enrolled installation the service also checks the device key against a signed roster. Anyone who can replace the programs, state directory or keychain can change this trust boundary.

Device enrolment is optional and applies to one state directory. It covers local admission and optional direct connections to other paired devices. An owned SSH worker can [require signed queue tickets, leases and commands](worker-queue.md#require-signed-launches) in addition to SSH authentication. Pairing does not expose a remote shell or turn on remote placement. Agent credentials require an enrolled installation and a current signed grant.

## Start a roster

On the admin machine, stop the admission service when it has no clients. Initialise the roster once.

~~~sh
xt daemon stop
xt device init
xt device status
~~~

The admin and device use separate Ed25519 keys. Desktop private keys live in macOS Keychain or in the Linux Secret Service through /usr/bin/secret-tool. A [dedicated systemd worker](installed-worker.md) gets its device seed from an encrypted service credential. That pairing path pins a preconfigured admin and cannot create a roster or approve other devices. The state directory holds public identifiers, the pinned admin public key and signed roster revisions. A missing private key stops signing. Repeating init on an enrolled machine leaves the keys alone.

## Check membership

`xt device status --json` and the Devices panel in `xt ui` show the latest signed list held on the machine running the console. They read public keys only. Expand **Public keys** to compare the admin, this device and its peers. This is a membership check. It cannot establish whether a device is online, holds the private key or has received the newest revision from another computer.

The `roster` field of the [local snapshot](local-api.json) uses `local` for an unenrolled installation. A verified revision reports `trusted` or `revoked` for this device, the revision as a decimal string, and the public keys. If the newest file fails verification the CLI exits unsuccessfully. The console reports `invalid` and withholds device keys and current spending limits until it can verify the roster again. No older revision is substituted.

## Pair in the browser

On each machine, start `xt ui --pairing` and open its own private link locally. A target config is optional. **Keep this link with a trusted administrator.** A holder can initiate enrolment and use the local keychain to change device trust. The default console, demo and target setup link do not enable pairing. Agent credentials cannot open a live console.

1. On the admin computer, choose **Create roster** under **Devices** if it has no roster yet. Confirm only when this is the machine that should hold the admin key. An existing trusted admin can skip this step.
2. On the new computer choose **Join a roster**. Enter its private IP with port zero, such as `192.168.1.23:0`. The default loopback address works on the same computer or through an existing tunnel. Choose **Show code**.
3. On the admin computer choose **Approve device**. Enter the address including the allocated port and the code from the new computer. The code works once and expires in two minutes. Keep both private links and the code out of shared messages and logs.
4. Confirm the device and admin public keys match on both screens. The signed list updates automatically on these two computers. Other devices still require [roster distribution](#distribute-changes).

An active daemon prevents creating a roster or joining one. The console leaves the daemon and its work running. Wait for it to be idle before stopping it. Closing a waiting invitation releases the pairing listener. Approval commits the roster before the reply, so a disconnect cannot undo an approval that has already happened. Check both lists after a lost reply and repeat from the new computer with a fresh code if needed. Pairing reuses the pending device key.

[Create a roster](images/create-roster.png) · [Paired device on a phone](images/joined-phone.png)

Both interfaces use the same exchange. For example, the admin can enter a browser invitation with `xt pair --approve ADDRESS:PORT`. The [local API](local-api.json) exposes `POST /v1/pairing` only with the separate opt-in. A `listen` request returns an event stream. The first event carries the one-time code. No snapshot, polling endpoint or approval receipt contains it.

## Pair a device

On a new device with no existing roster, stop its idle service and run the following command. Replace the sample address with a private address assigned to the new device.

~~~sh
xt daemon stop
xt pair --listen 192.168.1.23:0
~~~

With no listen argument the listener is on 127.0.0.1 and requires a local connection or an existing tunnel. A zero port asks the OS to choose one. The command prints the approval command and a random one-time code. On the admin device run the printed approval command with the chosen port, then type the code into the prompt. Keep the code out of shell history. Check the device public key shown at both ends.

The listener accepts one connection within two minutes. Each side uses SPAKE2 with a distinct role. The joining device signs the exchange transcript to prove possession of its private key. ChaCha20-Poly1305 protects the proof and the admin's response with a fresh exchange key and separate nonces for each direction. The admin verifies the proof before committing a new roster. The new device verifies the signed roster includes its key before installing it. If the final reply is lost, repeat pairing with a fresh code. The joining device reuses its pending public identifier.

## Check a paired device

On the device you want to reach, choose one of these foreground listeners. Replace the private IP with one assigned to that machine. Port zero asks the OS to choose a port.

~~~sh
# Exchange signed rosters only
xtd peer --listen 192.168.1.23:0

# Also let members read capacity for one local target
xtd peer --listen 192.168.1.23:0 --target here
~~~

The listener prints its bound address and device public key. Check that key against `xt device status` on the calling machine. Supply the actual port and key. Both commands below exchange signed rosters. The second also requests the named target.

~~~sh
xt peer DEVICE_PUBLIC_KEY --address 192.168.1.23:45000
xt peer DEVICE_PUBLIC_KEY --address 192.168.1.23:45000 --target here --json
~~~

In `xt ui --pairing`, choose **Devices → Check device**. Select the peer, compare the full public key, enter its address and optionally enter the offered target. The dialog uses the device key in the local system keychain. It refuses an outdated roster selection. Reopen it after a membership change. Check results stay in the dialog and are cleared when you edit the inputs.

[Desktop capacity check](images/peer-desktop.png) · [Phone layout](images/peer-phone.png)

* Use a numeric loopback, private IPv4, shared IPv4 (`100.64.0.0/10`) or unique local IPv6 address. This device check requires a direct connection. It excludes wildcard listeners, public IPs, automatic discovery and SSH fallback. For a [worker behind a private relay](direct-worker.md#use-a-private-relay), use `xt targets --probe NAME`. Stop the listener with Ctrl-C. Restart it to pick up changed target settings.
* A successful member exchange shares the signed roster, including public grants and their secret **names**. Only higher revisions signed by the pinned admin take effect. A stale member still on the current list gets a correction. For a capacity check the client then opens one new connection and signs a fresh check. A lost reply can leave one side updated. Check revisions on both machines.
* Adding `--allow-agents` to the target listener permits a current `XT_KEY` scoped to that target to check capacity. An agent presents a roster revision and signature. It cannot request a sync or receive a corrected roster. A member needs to sync both machines after a change.
* The [report](local-api.json) contains the device key, decimal revision and either `null` or a sample with configured tags, OS, architecture, CPU count, memory and disk availability, timestamp, slot counts and hold status. An idle slot on a held target is still unavailable. A sample reserves nothing. Neither command sends a workspace or runs a job.

To send jobs between trusted machines, configure an [owned direct worker](direct-worker.md). Pairing alone grants no job access.

## Distribute changes

[Signed SSH workers](worker-queue.md#automatic-roster-sync) exchange roster changes on member probes, queue submissions and leased commands. To reach a worker before it receives another job, use `xt targets --probe NAME` or [Check target](console.md#check-a-target) from an up-to-date member device. An agent key cannot propagate an update.

Use the admin device to revoke a public key. [Sync with each remaining device](#check-a-paired-device) or transfer the exported signed file as shown below. Import accepts only a higher revision signed by the pinned admin. Changes reach each machine only when it syncs or imports a revision. A device absent from your current list must use file import to catch up if you cannot identify it as trusted. The service rechecks queued requests before admission. Removing a device does not cancel a command already launched.

~~~sh
xt device revoke PUBLIC_DEVICE_KEY
xt device export > roster.json
# On the other enrolled devices
xt device import roster.json
~~~

## Agent grants

The admin issues a separate Ed25519 key for each agent. The secret appears on stdout once, prefixed with `xt1_`. Capture it without shell tracing. Keep member credentials and an agent's environment separate. The client consumes `XT_KEY` before launching tools, supervisors or Git.

~~~sh
builder_key=$(xt agent new ios-builds --targets here,mac-pool --secrets ASC_API_KEY --budget 5usd --expires 8h) || exit 1
XT_KEY="$builder_key" xt run -t here -- cargo test
unset builder_key
xt agent ls
xt agent revoke ios-builds
~~~

* The signed grant binds a unique name, public key, issuing device, Unix expiry, allowed targets, secret environment names and a budget in millionths of a US dollar and its period. The defaults without a template are eight hours, no secret grants and a zero lifetime allowance. Older grants omit the period and keep lifetime accounting. Use `--period monthly` for UTC calendar months. Target groups expand when the key is issued. Adding a machine to a group later does not widen an existing grant.
* Agents may classify, run, list their own work, view their own logs and cancel their own runs. Members control keys, the daemon, setup and approvals. The daemon accepts a signed wait for the agent’s own ticket. A separate signature binds the command digest, workspace, resources, original eligible targets, run ID, process ID, timeout and payment timing to the grant. Resource probes can update the ticket's observations. A signed caller cannot publish or join a shared output stream yet.
* An agent can use owned machines within its grant. Interception requires permission to run locally. SSH movement also requires the destination and an enabled movement policy. Explicit GitHub and CircleCI dispatch is limited to the issuing device so concurrent requests share one ledger. Oracle's shared rental sessions do not yet support agent attribution and are refused for agents.
* A secret grant allows that exact secret-like environment name through the local filter. It does not load or store a secret. SSH still needs the target or command to request forwarding. Third-party runners retain their separate restrictions. This filter recognises common credential names and cannot identify every secret. Keep unrelated credentials out of the agent environment.
* Revocation and expiry are checked on submission, before claiming the slot and while waiting. Active clients check for grant changes in their cancellation loops, normally once per second. Revocation uses the existing supervisor and provider cleanup paths. Other devices only see changes after roster import or member sync. Unconfirmed charges stay reserved.

For an agent lease, the client records the public principal and caps the hard deadline at the grant expiry. Listing, executing, attaching and releasing with a key check ownership. The session launcher signs the grant, lease record and exact program together. It sends just that signature over a one-use pipe to the background owner. The owner verifies it against the current roster and watches for changes. It cannot sign a second launch. Importing a revocation retires idle leases on this client. If a host cannot confirm release, restore connectivity and run `xt reconcile` as a member.

All of this relies on a trusted operating system account and configuration. A caller that can alter the account, environment, program or local state can bypass a local client. These controls do not isolate hostile shell code. Use separate machine or OS boundaries for untrusted agents.

### Spending

The client prices CI overage from the target's `price_per_minute`, expressed in USD per provider unit. Eligible included minutes are deducted before calculating the maximum charge. A missing price prevents paid dispatch under an agent or member budget. A charge above any applicable agent, member or team budget or a paid request with `--paid ask` waits outside the allocation queue. The caller retains the original arrival time and requires a fresh slot check after approval.

The recorded decision covers a single run ID, command digest, snapshot, target, principal, billing account, exceeded limits and maximum charge. An enrolled installation requires a current device signature. Agent approvals require the issuing device. Unenrolled member requests use the local account. An operator can cancel or deny a request while it waits. Approval does not increase the key's limit for future runs.

The optional `xt ui --approvals` session delegates decisions to the holder of the console token. The server checks the bearer token, exact host and origin, the quoted request revision in `If-Match` and the pending request under lock. Both the CLI and the console use the same signing checks. Keep the link private and stop the server to withdraw access.

The monthly ledger retains the public principal even after a key is revoked. Lifetime totals use all local months. Member and team budgets use the month in which a run started. An outstanding CI reservation also counts against the current month until settlement. Entries without an account use the current local device assignment when available. Current limits appear only on the current month. Pending jobs retain the original price and reservation until settlement, even if config changes. These are estimates based on local usage and the configured tariff. Spending outside this installation, provider-specific rounding and undisclosed fees are outside this calculation.

## Paired connection protocol

The [peer schema](peer-protocol.json) describes one request and one reply per connection. TLS 1.3 uses ALPN `crosstown-peer/1`, the device's Ed25519 [raw public key](https://www.rfc-editor.org/rfc/rfc7250.html) and [rustls signature verification](https://docs.rs/rustls/latest/rustls/crypto/fn.verify_tls13_signature_with_raw_key.html). The client checks the exact pinned public key before sending the request. Each JSON body has a four-byte unsigned big-endian length prefix and a 160 KiB limit. The listener accepts up to 16 simultaneous handshakes and bounds the initial exchange to 12 seconds.

The caller signs the compact UTF-8 JSON encoding of `["crosstown/peer-request/v1",binding,request]` with Ed25519. The binding is the lowercase hexadecimal encoding of 32 bytes of TLS exporter output with label `EXPORTER-crosstown-peer-v1` and no context. Use the typed request with object keys recursively sorted, omit empty agents and omit the default lifetime period. Preserve integer precision. The signature covers both peer keys, the admin, membership evidence, operation and target.

The listener verifies the connection-bound signature and membership before returning a sample. A `current` reply must match the local revision and roster signature. `refresh` contains only the admin-signed roster for a remaining member. `refused` conveys no details about the grant or machine. Only the separately enabled [direct worker](direct-worker.md) accepts a signed `worker` operation. It checks an explicit list of public keys in addition to the roster and requires a second confirmation before opening a stream.

## Wire format

The [JSON Schema](local-protocol.json) describes local control frames. Fields containing keys, signatures and challenges use lowercase hexadecimal. The service issues a fresh 32-byte challenge in its greeting. For each request the client signs a compact UTF-8 JSON array in this order.

~~~json
["crosstown/local-request/v2","CHALLENGE",0,"DEVICE_PUBLIC_KEY",{"op":"status"}]
~~~

The sequence starts at zero and increases by one per request on this connection. The request object has field order op, run, key. Status and stop have only op. Publish has op and run. Wait includes key with JSON null when sharing is unavailable. The service verifies the signature and keeps the same public key for the connection. The client checks the service PID against the kernel and validates the protocol version.

The roster's signature covers the compact UTF-8 encoding of the following array. Public keys must be unique and sorted in ascending byte order.

~~~json
["crosstown/roster/v1","ADMIN_PUBLIC_KEY",1,["DEVICE_PUBLIC_KEY"]]
~~~

For rosters with agent grants the signature covers `["crosstown/roster/v2",admin,revision,devices,agents]`. Agents are sorted by public key and each object's fields are sorted lexicographically. Device-only rosters continue using v1. Upgrade all clients before distributing grants. The local envelope's device field carries the signing public key for either role.

A probe reply asks the client to refresh capacity outside the queue lock and submit a fresh signed wait. A ready reply permits the caller to recheck the ticket and acquire the slot under the queue lock. Publishing starts a one-way stream from the original caller to the service. Joined starts a stream from the service to the joining caller. Each frame has a one-byte tag followed by a big-endian unsigned 16-bit length and that many bytes, up to 16 KiB. Tags 1 and 2 carry stdout and stderr. Tag 3 carries a four-byte signed big-endian exit code. A disconnection without that final receipt is an error. There is no implicit retry.

## Local terminals

A local session runs under the same OS account as the caller. Its input socket is separate from the admission service. The socket directory is private to the account. Both ends check the peer UID and the attaching client checks the server PID against the active run owner. The CLI holds an exclusive attachment lock for the duration of the connection. Members on the originating machine can attach. An agent needs the same active grant that created the session. Pairing a device does not share terminals.

The private input stream carries a two-byte big-endian length followed by up to 4096 bytes. Zero introduces a resize with two more big-endian 16-bit values for rows and columns. On Ctrl-] the client sends 65535 and waits for the same value back. The server acknowledges after writing all preceding input to the PTY. An unexpected disconnect leaves the terminal running. Output goes to the ordinary private run log and attaching clients follow it independently. The terminal program can echo sensitive input to that log, so protect access to state and the local UI.

## Direct terminals

On a [direct worker](direct-worker.md), `xt exec --tty` binds a foreground terminal to the lease and its signing key. The listener opens separate authenticated channels for input and output. The worker checks the key against the terminal owner before accepting keys, following a log or removing a completed transcript. Only the original launch can start the command. Anyone with filesystem access as the worker user can still read transcripts.

For a [detached agent session](direct-worker.md#keep-a-terminal-running), the initiating client signs a temporary public key and separately signs the digest of exactly one terminal launch. The background process passes the temporary private seed only to its own transport helpers over an anonymous pipe. The agent credential stays with the initiating client. The original signer can attach directly. A [device invited at launch](direct-worker.md#share-a-terminal-with-another-device) can also use the separate `attach` and `restore` channels. Each checks the signed launch’s device list, the original reservation binding and current worker policy. The invited device cannot use the owner’s `keys`, `keys-view`, `follow`, `port` or `terminal-ack` channels under its own identity.

The optional `channel.session` field holds the public permit. The agent signs the following operation with the [worker signature format](worker-queue.md#signature-format), using the target’s worker directory and grant scope.

~~~json
["session-v1", "PUBLIC_KEY", "HELPER_SHA256", "WORKSPACE", 1, "LEASE_ID", "RUN_ID", "COMMIT", 1797382800000000]
~~~

The integer after the workspace is the slot. The last integer is the lease deadline in Unix microseconds. The peer request still names the original agent and uses its current roster proof. Its connection-bound signature uses the temporary key. The worker verifies both signatures, the original grant, the helper and the requested operation. A changed grant or a revoked key invalidates the permit for new connections. Update both rosters after revocation and inspect any running jobs.

The permit allows inventory and capacity checks, transfer of the named snapshot, one separately signed terminal launch, output and declared forwards for this run. It cannot reserve another slot, run another command or attach a keyboard. For up to 60 seconds after the lease deadline, only status, cancellation, transcript acknowledgement, removal of the snapshot pin and lease release are allowed. The agent grant must remain valid throughout. A forwarded port also requires the live terminal, matching signer and port declaration. Anyone on the calling machine can reach its loopback listener.

## SSH terminals

On an owned SSH target, the native helper holds a reservation with a shared slot lock. A second lock serialises commands. The host records the lease ID, workspace, expiry and last confirmed checkout. The client saves the destination and helper digest before sending the grant request. A missing reply triggers release by ID, even if the grant request has yet to arrive. An unconfirmed release stays visible for reconciliation.

The SSH account owns the program, terminal socket and private transcript. The original client's background session process maintains a local copy. A disconnected output reader can only request more bytes. It cannot launch a command. After checking the final byte count and saving the receipt, the client requests deletion of the host transcript. A failed transfer, interrupted session or lost cleanup request can leave that private transcript under the host work directory. Protect both accounts and both sets of logs.

SSH sessions forward only the loopback TCP ports requested at launch. Each connection opens a channel to the native helper for the current run. The helper checks the live terminal and its list of ports before connecting to the host's IPv4 loopback. Up to 32 connections per session can be active at once. This exposes the forwarded services to other local processes. Use application authentication where necessary. Pairing alone does not authorise an attachment or a port.

## Signed run records

Completed runs have an Ed25519 signature over their final metadata, placement, available measurements and charges, result summary and artifact manifest. A local command runs in a live directory so its payload digest can be null. The command line, test messages, relative paths and principal are visible. Keep secrets out of literal arguments and review the file before sharing it. A signature covers what the client recorded. It cannot establish that a remote machine executed the command honestly.

~~~sh
xt record RUN > run.json
xt verify run.json --json
xt verify run.json --key TRUSTED_PUBLIC_KEY
~~~

Preserve the original compact JSON encoding. Verification checks the signature and trusts a current device on the local roster, the matching local copy for a temporary signer, or the public key you supply. Get that key separately through a trusted channel. Copying a key from the file itself lets its author choose whom you trust.

Newly enrolled clients sign with their device key. For an earlier installation, repeat `xt device init` once to enable signing with the existing device key. Until then, and on an unenrolled installation, each record uses a new temporary key. Its local copy is only as trustworthy as the state directory. A signing failure after execution emits a warning and leaves the command's exit and accounting intact. The client never reruns a command to make a missing record.
