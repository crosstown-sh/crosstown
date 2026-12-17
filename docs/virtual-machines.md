# Disposable Linux VMs

This experimental target runs one command inside a fresh copy of a Linux disk. It uses the host's existing QEMU installation and KVM access. It does not provision a cloud machine or need a Crosstown account. Use a trusted image and trusted workloads. A physical KVM boot and independent isolation review are still outstanding.

## Prepare a guest image

Use a known-good **raw** x86-64 Linux disk that boots with QEMU's q35 machine, default BIOS, virtio block storage and virtio serial ports. The example uses systemd and udev. Include Git, a POSIX shell and every compiler or dependency the command needs. There is no network adapter. Use a filesystem UUID for the root device. Leave enough writable space for the packed snapshot, unpacked checkout, build, results and temporary files. Remove any credentials, private data and provisioning agents from the image.

Build a matching client and guest worker from the same revision on Linux with `cargo build --locked --release --bins`. Check that the guest can run the Linux `xtd` executable with its available libraries. The [example service](../examples/vm/crosstown-guest.service) invokes this worker exactly once. Its [launcher](../examples/vm/crosstown-guest) opens the named virtio port for input and output. Diagnostics use the journal. See [systemd service lifecycle](https://man7.org/linux/man-pages/man5/systemd.service.5.html) and [QEMU machine and character device options](https://www.qemu.org/docs/master/system/invocation.html).

Run these steps **inside the guest image during preparation**, with the Linux `xtd` and the three example files in the current directory. They assume a new dedicated system account and an empty `/xt`. Enable the service for the next boot. Do not start it during image preparation.

```sh
useradd --system --user-group --home-dir /xt --shell /usr/sbin/nologin xtguest
install -d -o xtguest -g xtguest -m 0700 /xt
install -D -m 0755 xtd /usr/local/bin/xtd
install -D -m 0755 crosstown-guest /usr/local/libexec/crosstown-guest
install -D -m 0644 99-crosstown.rules /etc/udev/rules.d/99-crosstown.rules
install -D -m 0644 crosstown-guest.service /etc/systemd/system/crosstown-guest.service
systemctl enable crosstown-guest.service
```

The [udev rule](../examples/vm/99-crosstown.rules) grants the guest group access to the job port. Keep that account separate from interactive logins. Shut the image down cleanly. Protect its contents against writes. Record the reviewed file's SHA-256 and exact byte length on the host. Rebuild the image and review the new digest when changing tools or the guest worker.

## Configure an owned machine

Use an x86-64 Linux host with read and write access to `/dev/kvm`. Choose a trusted executable without elevated permissions. Check the disk against the digest from preparation. Put the absolute QEMU and disk paths, exact size, digest and fixed shape in a copy of [provider.toml](../examples/vm/provider.toml). Put the same `sha256:…` ID in a copy of [target.toml](../examples/vm/target.toml). The all-zero example is a placeholder. Each provider can list multiple approved images. The target selects one by digest. Put shared labels on the provider and image-specific tool labels on the target.

From the directory containing the edited files, review and add the target.

```sh
xt add guest --from target.toml --provider-from provider.toml --dry-run
xt add guest --from target.toml --provider-from provider.toml
xt targets --probe guest
```

A probe checks capacity, access to KVM, the executable and the disk's file type and size. It never boots the guest. The workspace shows the digest and shape. The host's disk path and QEMU path are omitted. The check does not attest the contents of the disk. For local VM targets, `xt doctor` hashes the image and also checks the other configured targets, which can include settling billable machines. Run it only in an appropriate workspace.

## Run on an owned worker

An owned Linux x86-64 worker can provide this same guest to a Mac or Linux client. Use one private directory on the worker for all clients sharing its slots. Set up a [native worker queue](worker-queue.md#set-up-a-trial) with matching builds. Keep the worker account unprivileged. Install the edited `provider.toml` **on the worker** as `vm.toml` beside `queue.toml`. Use a regular file owned by the worker account with mode `0600`. Keep the raw disk and executable paths out of client configuration.

To dedicate that queue to VMs, set the following top-level values in `queue.toml` before any trust tables. Keep existing trust and resource limits. Size reservations for the worker, including space for source packs and returned files.

```toml
slots = 1
minimum_runtime = "vm"
```

For SSH, edit [worker.toml](../examples/vm/worker.toml) on the client. Set the host, absolute worker directory and exact digest. When client and worker platforms differ, set `xtd_path` to the local path of the Linux x86-64 helper. For a [paired worker](direct-worker.md), use the existing `kind = "xtd"` connection and device key with the same `worker_queue`, `image`, `runtime` and `egress` values. Keep the listener and client builds in sync. Ordinary SSH access still grants the account's normal shell permissions. Use the paired connection to enforce restrictions on Crosstown operations without providing shell access.

```sh
xt add remote-guest --from worker.toml --dry-run
xt add remote-guest --from worker.toml
xt targets --probe remote-guest
```

The probe checks worker capacity, the approved image, KVM access and file size. A worker doctor check uses the same probe. The worker hashes the private disk copy at launch. The workspace shows a requested digest before a successful check and the confirmed resources afterwards. A missing policy or unavailable engine stops the run before sending source. Changing the approved shape after an offer invalidates the launch. A worker checks the owner's policy and signed grant again before sending a command into the guest. The worker holds the slot through removal and output staging.

Source crosses the worker account as a Git pack. Only the run's pinned, parentless snapshot enters the VM. The bare repository and uncollected archives can retain data on the worker after the disposable disk is gone. Use trusted accounts and arrange retention accordingly. Client disconnect or cancellation asks the worker to stop the hypervisor. A lost receipt leaves the outcome uncertain. Check status before deciding whether to run again.

## Run a command

After reviewing the image and accepting the cost of a local boot, run from a Git checkout. Choose a timeout long enough for disk copying, boot and the command.

```sh
xt run -t guest --need runtime:vm --need cap:offline --timeout 10m -- make test
xt run -t guest --no-source --timeout 5m -- uname -m
```

The target defaults in the example keep automatic placement off. A tag cannot make an ordinary host a VM. Admission counts the whole disk, assigned memory and vCPUs against the host alongside other local claims. Leave a host reserve for the hypervisor and source staging. Requests exceeding the approved CPU or memory are refused. A positive guest disk-space requirement is refused because the host cannot infer free space inside a raw disk.

The machine running QEMU hashes every byte while copying the disk to a private anonymous file. A digest mismatch stops launch. The command receives a parentless snapshot over a dedicated serial channel after the guest handshake. Selected files and an empty working directory are also supported. The guest can write environment assignments to `$XT_ENV` during setup. Standard output, standard error, exit status, [test reports and requested files](../README.md#test-results-and-artifacts) return over that channel. A wrong run ID, truncated reply or oversized frame fails the exchange. A lost reply never causes a silent retry.

The machine running QEMU stops and reaps it before processing returned files. The disk disappears with the last open descriptor. Linux requests a kill signal for the hypervisor on loss of the owning thread. `xt sweep guest` reconciles interrupted records after the owner lock has gone. There is no live migration, reusable lease, terminal, host mount, shared cache, managed download, secret injection or artifact upload. Explicit environment values and the snapshot can themselves contain sensitive data. Review them before dispatch. See the [trust limits](threat-model.md).

## Verify on KVM

The [opt-in hardware trial](../tests/standalone-vm.py) requires Python 3.11+, Git, `qemu-system-x86_64`, a matching client and guest, an approved image and enough space for at least one complete copy in the temporary filesystem. It boots several times. Set `XT_TEST_VM_DISK` and `XT_TEST_VM_SHA256` to the absolute raw disk path and independently reviewed lower-case digest without its prefix. Then run from the checkout.

```sh
XT_TEST_KVM=1 XT_TEST_BINS="$PWD/target/release" python3 tests/standalone-vm.py
```

For the worker variant, add `XT_TEST_WORKER=1` to the same command. Run as an unprivileged user. It exercises a real native worker through a local SSH stand-in and a temporary queue that requires VMs. It also boots several times.

The trial uses temporary config and state. It checks dirty and selected inputs, no source, absence of a network device, output bytes, JUnit, the signed receipt, cancellation, owner death and the unchanged base digest. For a protocol-only trial without a hypervisor, build `xtd` locally and run `XT_TEST_BINS="$PWD/target/debug" cargo test --lib kind::vm:: -- --include-ignored --test-threads=1`. That exercises the worker in a disposable directory with a trusted test command. It provides no VM isolation.
