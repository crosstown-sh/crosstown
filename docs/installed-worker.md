# A dedicated Linux worker

Use this preview on a separate Linux x86-64 KVM host you administer. It accepts signed jobs from explicitly named devices through a [private relay](direct-worker.md#use-a-private-relay). Each command needs an approved, disposable [offline VM](virtual-machines.md). Host shells, terminals, forwarding and host leases are unavailable. Running work still requires trust in the guest, QEMU, all allowed clients and the administrators of the host. Keep untrusted workloads off the machine.

The worker can start at boot without a desktop login. Its [systemd unit](../examples/worker/crosstown-worker.service) requests a [dynamic user, private state and service credentials](https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html). The same account runs the supervisor and QEMU. The hypervisor and other processes under that account are inside the trust boundary. A guest receives no host mount, device signing key or network interface. A service restart can interrupt work. Drain before maintenance.

Use [the login queue](../README.md#running-the-local-queue-at-login) for your own local commands. Keep any SSH workers and existing state directories separate. This preview has passed simulated pairing, revocation and relay tests. Testing the service lifecycle and KVM together on a real host remains open.

## Prepare a fresh host

1. Check that the host supports systemd system services, encrypted credentials, dynamic users, `systemd-run`, Git, Bash, QEMU, the `kvm` group and read/write access to `/dev/kvm` for that group. Use a host with enough disk for an anonymous copy per running VM. Keep the base disk outside home directories and temporary directories.
2. Use a trusted build of `xt` and `xtd` from the same revision. In a preview bundle run `sha256sum -c SHA256SUMS` from its root. Verify the source of the bundle independently. The checksums only detect changes relative to that manifest.
3. On the administrator’s machine run `xt device status --json`. Check `status` is `trusted`. If needed, [start a roster](device-trust.md#start-a-roster). Copy the public `admin` field into a private copy of [worker.toml](../examples/worker/worker.toml). For `allow_keys`, use the **device** key of each allowed caller on that roster. Keep the admin signing key out of the caller list. Never put an agent credential in the file. For an agent, also enable `allow_agents`, list its public key and grant this target.
4. Set a private relay address and a unique target name. The worker builds its signed queue policy from `[queue]`. It supplies the trust directory and requires VM isolation. Set [hours, idle or power checks](worker-queue.md#wait-for-the-owner) here if needed. On a headless machine omit checks that cannot be measured.
5. Prepare [a trusted raw disk](virtual-machines.md) with a matching guest worker. In a private copy of [provider.toml](../examples/vm/provider.toml) named `vm.toml`, set the actual absolute paths, digest, size and shape. The worker account must be able to read the disk. Restrict writes to administrators.

Keep the binary and policy files in a trusted staging directory. Verify a fresh installation before copying anything. An existing static user or group named `xt-worker` could cause systemd to reuse an unrelated identity. Stop if either exists or if any destination is already in use.

```sh
getent passwd xt-worker
getent group xt-worker
./xt setup xtd --worker --print
./xtd --build-info
```

The following steps assume the current directory holds `xt`, `xtd`, `worker.toml` and `vm.toml` as prepared above. Run as an administrator. The service and transient control operations need system service management privileges. On a host without an interactive authorization agent, use the administrator's trusted installed copy of `xt` with the required privileges.

```sh
(
  set -eu
  for name in /etc/crosstown-worker /etc/systemd/system/crosstown-worker.service \
      /var/lib/crosstown-worker /var/lib/private/crosstown-worker /usr/local/lib/crosstown/xtd
  do
    if sudo test -e "$name" || sudo test -L "$name"; then echo "Already present $name" >&2; exit 1; fi
  done
  if getent passwd xt-worker || getent group xt-worker; then exit 1; fi
  ./xt setup xtd --worker --print > crosstown-worker.service
  sudo install -d -m 0755 /usr/local/lib/crosstown
  sudo install -m 0755 xtd /usr/local/lib/crosstown/xtd
  sudo install -d -m 0700 /etc/crosstown-worker
  sudo install -m 0600 worker.toml vm.toml /etc/crosstown-worker/
  head -c 32 /dev/urandom | sudo systemd-creds encrypt --with-key=host --name=device - /etc/crosstown-worker/device.cred
  sudo systemd-analyze verify ./crosstown-worker.service
  sudo install -m 0644 crosstown-worker.service /etc/systemd/system/
  sudo systemctl daemon-reload
)
```

The [encrypted credential](https://www.freedesktop.org/software/systemd/man/latest/systemd-creds.html) is bound to this host. Back up the host according to your key policy. Do not replace the credential on retry. Losing it requires revoking the worker and enrolling a fresh identity.

## Pair, start and verify

In a private interactive terminal on the new worker, use an address the administrator can reach. A [transient service](https://www.freedesktop.org/software/systemd/man/latest/systemd-run.html) under the worker identity opens one temporary pairing listener. Use loopback with a trusted tunnel where appropriate. Keep the code private.

```sh
./xt setup xtd --worker --pair-at 192.168.1.23:45100
```

Run the displayed `xt pair --approve` command on the admin machine, enter the code, and compare the public keys on both sides. A failed attempt can be retried with a fresh code and the same device key. The worker checks the expected admin before saving the roster. An enrolled worker refuses to pair again. The admin may already have signed a revision if the reply was lost. Review the roster before retrying.

On the relay machine, [start the private relay](direct-worker.md#use-a-private-relay) using the worker's new public key and the approved source IPs. On the worker run

```sh
./xt setup xtd --worker
./xt setup xtd --worker --control status
```

The first command enables the staged unit and starts it. A [ready notification](https://www.freedesktop.org/software/systemd/man/latest/systemd.service.html) means the worker checked its identity, policy, image sizes, QEMU and KVM access. The full image digest is checked when copying the disk for a job. Confirm connectivity separately. Normal operation uses outbound connections only.

On a paired client, edit [target.toml](../examples/worker/target.toml) with the relay address, worker public key, exact image digest and slot count. Use the same name as the worker. Only the probe connects. Neither setup nor the probe requests a guest boot.

```sh
xt add studio --from target.toml --dry-run
xt add studio --from target.toml
xt targets --probe studio
```

For an authorized hardware trial, run a disposable command using the [worker VM guide](virtual-machines.md#run-on-an-owned-worker). Check the signed receipt, relay route and returned output. Repeat the probe after reboot, before any user login. Check that an unauthorized key and a host job are refused. A relayed result archive has an 8 MiB limit.

## Lend an idle Linux desktop

Lending is off by default. It requires the dedicated system worker, a signed VM-only queue, working system-wide logind idle hints and a power supply reporting mains power. Both ends should run a build that understands `preempted` before sharing the workspace. Use a dedicated work directory. The service keeps the worker separate from your user account.

Move any idle, battery and hours settings out of `[queue]`. Add the following top-level table to the administrator’s `worker.toml`. Keep `slots` and `minimum_runtime = "vm"` in `[queue]`. Drain and stop the service before changing policy.

~~~toml
[lend]
idle_for = "10m"
hours = "19:00-08:00"
on_battery = false
cpu = 4
mem = "8G"
cache_disk = "32G"
runtime = "vm"
yield_after = "45s"
~~~

Hours are optional and use UTC. The worker checks every approved VM shape against the limits at startup. Two slots with these limits permit at most two vCPUs, 4 GiB RAM and 16 GiB of disposable disk per VM. The disk limit covers the disposable VM copies. Allow additional space for the base image, transfers, records and host overhead. Use a filesystem quota for a hard limit on all service storage.

The worker waits until the owner is idle on mains power. Missing readings prevent admission. VM processes start with background CPU priority. If the owner returns, the service waits for the configured grace period. It resets the timer if the console goes idle again. Losing power confirmation, losing idle readings or reaching closing time also starts the timer. This uses the desktop’s reported activity, which can lag input. Check the desktop’s idle reporting before relying on it.

A stopped VM must be reaped before the supervisor writes a preemption receipt. The client records `preempted` and by default returns 125. An ordinary guest exit of 125 is still a completed command. Review partial output or side effects before submitting a new job. The client never silently replays the command. The worker's control status reports lending limits. `xt targets` and the dashboard show the grace period after a probe. Use `--control drain` to close registration. Existing tickets can finish.

### Pause lending and reclaim this computer

With `[lend]` configured, the local administrator can pause lending without stopping the service. Use the [Linux tray](tray.md#platforms) or the following commands on the worker.

~~~sh
xt setup xtd --worker --control pause-lending
xt setup xtd --worker --control status
~~~

Check `lending.paused` and `occupied` separately. A pause refuses new requests and outstanding tickets, including offers in transfer. Running lent VMs get the configured grace period before handback. If a VM finishes first, its result stands. Pausing alone does not prove that the machine is empty. A fresh client probe reports `lending paused by owner`.

Use `xt setup xtd --worker --control resume-lending` to allow new loans when idle, power and hours permit. This leaves maintenance drain in place. A plain `resume` ends a drain and preserves any lending pause. Both controls survive a restart. Use [drain](#drain-change-or-retire) when existing work should finish. Only the system worker with an existing lending policy accepts these actions. A borrower cannot change them.

The worker does not prevent system sleep or evict host caches. The handback tests use a real child process and a simulated guest stream. Physical KVM and desktop power tests remain open.

### Retry after an owner reclaims a VM

Only opt in for a command that is safe to repeat. A partial attempt can already have produced output. Check `xt run --help` for `--retry-preempted`. For a group named `lab` with two compatible VM workers, use the following.

~~~sh
xt run -t lab --retry-preempted --timeout 15m -- cargo test
xt ps --all --json
~~~

After a verified handback and confirmation that the VM was removed, the client can queue **one** new attempt. It returns the second attempt’s exit status. Both attempts stream to the caller. Each gets its own ID, log, slot admission and signed run record. The retry has `retry_of` set to the first ID. Use `xt logs RUN --placement` to inspect the decision and `xt logs RUN` for that attempt’s output.

- The retry stays within the original eligible targets. Choose a group or `auto` to allow movement. Naming a single target keeps the run there.
- The other target must offer an owned offline VM with the same pinned image, snapshot, setup and configured environment. A paired worker can move to another authenticated device or a compatible local VM. Keep distinct SSH host names for distinct workers.
- The command keeps its remaining timeout. Waiting for another slot is separate. Admission, owner availability and agent grant checks apply again.
- No retry follows an ordinary exit, cancellation, timeout, ambiguous receipt or unconfirmed cleanup. A second preemption stops the request. With no eligible alternative the first attempt stays preempted.
- The flag applies to a single `xt run`. Shell interception, leases, sessions and sharded runs have no automatic retry.

In the [local console](local-submission.md#in-the-browser), choose **Automatic** under **Target**. When matching VM images are configured, **If an owner reclaims a VM** offers the same choice. A specific destination clears it. The typed `xt_run` MCP and HTTP requests use `retry_preempted: true`.

## Drain, change or retire

Use a single administrator for maintenance. Do not resume the worker concurrently. The control service uses the same account and queue without requesting the device credential.

```sh
./xt setup xtd --worker --control drain
./xt setup xtd --worker --control status
```

Wait for `drained: true`. Investigate outstanding tickets and unresolved slots. Do not delete locks. To reopen a running worker use `./xt setup xtd --worker --control resume`. To disable it after draining, use `./xt setup xtd --worker --uninstall`. This checks the queue again and disables and stops the unit. It preserves the staged files, roster, state, encrypted credential and base image. For a policy update, replace the root-owned files while stopped, start the worker again, check status and explicitly resume. The drain marker survives a restart.

For permanent retirement, first revoke the worker key on the administrator’s machine and remove its relay registration. Confirm the unit is disabled and inactive and no transient controls are running. Archive any required records. An administrator can then use [systemctl clean](https://www.freedesktop.org/software/systemd/man/latest/systemctl.html) with `--what=state` on the stopped unit to permanently delete its work, caches and roster. Remove the unit file, dedicated encrypted credential, policies and dedicated binary only after verifying their paths and ownership. Reload the system manager and verify the service, state and dynamic identity are gone. The separately managed base disk and unrelated installations stay untouched.
