# Linux containers on machines you own

Use a container when a build needs a clean Linux checkout or a test must run without outbound networking. Each command starts with a fresh copy of the queued snapshot. The checkout disappears at the end. Save anything you need with `--fetch`, `--artifact` or `--junit`.

## Try one image

Use an unprivileged account, an already running local Docker engine and a trusted Linux image that includes `/bin/sh`. The engine must support private cgroup namespaces and have access to your Crosstown state directory. The [target example](../examples/container/target.toml) starts with one slot, automatic placement off and no outbound network. Multiple images can share the [provider settings](../examples/container/provider.toml).

Start in a new shell at the Crosstown source root. Set `SOCKET` to your local Unix socket. A typical Linux path is `/var/run/docker.sock`. Docker Desktop on a Mac can use `$HOME/.docker/run/docker.sock`. Choose a locally cached image you trust.

```sh
trial=$(mktemp -d)
export XT_STATE_DIR="$trial/state" XT_CONFIG="$trial/targets.toml"
SOCKET=/var/run/docker.sock
docker --host "unix://$SOCKET" image ls --no-trunc
command -v docker
cp examples/container/provider.toml "$trial/provider.toml"
cp examples/container/target.toml "$trial/target.toml"
```

In the provider copy, set `client` to the absolute path of the Docker executable and `socket` to the socket path without the `unix://` prefix. In the target copy, replace the placeholder with the full image ID, including `sha256:`. You can get the exact ID with `docker --host "unix://$SOCKET" image inspect --format '{{.Id}}' IMAGE`. Use the image ID rather than a repository digest or mutable tag. Crosstown checks the local image and sets [Docker's pull policy](https://docs.docker.com/reference/cli/docker/container/create/) to `never`.

```sh
xt add guest --from "$trial/target.toml" --provider-from "$trial/provider.toml" --dry-run
xt add guest --from "$trial/target.toml" --provider-from "$trial/provider.toml"
xt doctor
xt run -t guest --no-source --need cap:offline -- 'printf "hello from %s\n" "$XT_TARGET"'
```

The preview checks configuration without contacting Docker. `xt doctor` asks the engine to confirm its identity, the Linux image ID and any configured architecture. It starts no jobs. Use `xt targets --json` to review the image, network policy and tags. To configure another image on this engine, keep the provider name and leave out `--provider-from`.

## Run on an owned worker

Choose an SSH or [paired worker](direct-worker.md) you administer. Use a dedicated, non-root account and a new private worker directory for the trial. The worker needs Git, a compatible native `xtd` and access to its own running Docker engine. By default the image must already be present there. Leave any active worker on its existing configuration.

1. On the worker, copy [worker.toml](../examples/container/worker.toml) to `WORK_DIR/container.toml`. Set `images` to the full image IDs this worker may use. Set the Docker executable and local socket under `[engine]`. The policy must be a regular file owned by the worker account. Use mode 0600. Keep the parent directory private.
2. For SSH, copy [ssh.toml](../examples/container/ssh.toml) on the client. Set `host`, `work_dir` and one approved `image`. For a different worker platform, supply `xtd_path` pointing to the matching worker binary on the client. Use `xt add guest-worker --from ssh.toml --dry-run`, review the preview, then repeat without `--dry-run`.
3. For a paired target, keep the device, queue and connection fields from the [direct worker guide](direct-worker.md). Add `runtime = "container"`, `image = "sha256:…"` with the complete ID and `egress = []` to that target. For either connection, tags and any configured `arch` describe the image. Set `auto = false` during a trial.
4. Run `xt targets --probe guest-worker` with your target name. Confirm capacity, then try `xt run -t guest-worker --no-source --need cap:offline -- 'pwd'`. Expect `/xt/src`. The host software inventory does not apply to these jobs.

To [require container jobs on the worker](worker-queue.md#require-a-runtime-on-the-worker), set `minimum_runtime = "container"` in the worker's `queue.toml` and enable `worker_queue = true` on all calling targets. The image list by itself governs guest requests only.

Worker containers require offline execution. Crosstown checks the cached image or approved plan, architecture and worker engine before sending the snapshot. The queue’s signed launch request, when enabled, covers the image, engine identity, network policy, command, source and output declarations. Under the slot lock the worker checks the policy again. An old helper or a changed engine stops the request. No shell fallback is available.

The worker keeps Git objects in its bare repository. It mounts a fresh checkout for each run. Before giving up the slot, it removes the container and stages requested outputs by run ID. It deletes each archive on acknowledgement. Interrupted transfers can leave archives in `WORK_DIR/run`. An unconfirmed removal leaves the ownership record there for `xt cancel RUN` or recovery before slot reuse. Restore the original engine and policy before retrying cleanup. Inspect `usage` in `xt record RUN` for the image, offline setting, exit and removal confirmation.

**Use trusted callers only.** The image list applies to the worker’s container operation. Anyone with shell access or unrestricted native worker access still has the permissions of the worker account, including any access to Docker. Offline mode covers the guest. The worker itself needs its normal connection to the caller.

## Approved image downloads

Use this when an owned machine has the right engine but may need to fetch an image before a job starts. Without `image_manifest`, the target remains cache-only. A job cannot choose a repository or turn on downloads.

The image ID pins the executable image configuration. The manifest digest pins the registry content to request. Get both from a release you trust and check the architecture. They are usually different. For a known local build, inspect the ID, platform and repository digests together.

```sh
docker --host "unix://$SOCKET" image inspect \
  --format '{{.Id}} {{.Os}} {{.Architecture}} {{json .RepoDigests}}' IMAGE
```

Start with the [complete local configuration](../examples/container/managed.toml) in a separate `XT_CONFIG` or adapt the following fields in your own file. Replace the example values below. Keep `image` in the target equal to the ID in the owner's source entry. Use `x64` for Docker's `amd64`, or `arm64` for `arm64`.

```toml
# Add these fields inside the container target.
image = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
image_manifest = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
arch = "arm64"
```

Append this entry to the [provider body](../examples/container/provider.toml) for a local target. In a full configuration use `[[providers.NAME.container.sources]]`, replacing `NAME`. For SSH or paired workers, put it in the worker's [container.toml](../examples/container/worker.toml) under `[[engine.sources]]` and keep the image ID in `images` too.

```toml
[[container.sources]]
repository = "registry.example/team/runner"
image = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
manifest = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
arch = "arm64"
```

The repository must start with an explicit registry hostname, optionally with a port. Omit the scheme, tag, digest, credentials and query. Use a single entry per image ID. The CLI runs with an empty Docker configuration. Use a registry accessible without supplying personal credentials.

```sh
xt targets --probe guest
xt run -t guest --no-source --need cap:managed_image --need cap:offline -- uname -m
```

A check reports `image_cached`. A false value means the machine has an approved source and still needs the image. It does not establish that the registry is reachable. A managed target can satisfy `cap:managed_image` whether warm or cold. The target list, preview and dashboard never cause a pull.

After admission Crosstown locks the image ID within the local state or worker directory and checks the cache again. A cache hit uses the exact local ID after checking the OS and architecture. A miss runs a digest-pinned pull and checks the resolved ID, Linux platform and architecture. A policy change, failed check or timeout stops the job before launch. Simultaneous jobs sharing this directory and image can reuse a single download.

Image preparation has a 15-minute limit and respects a shorter job deadline. The engine may finish a cancelled download. Offline guest networking starts with the container, so use a cache-only target when the host must avoid registry contact. Existing images stay in the engine until the owner removes them. In `xt record RUN`, `record.usage.image_manifest` identifies the authorised manifest and `record.usage.image_pulled` tells whether this run retrieved it.

## Run a project

From a project directory, select a compatible image and a command it provides. This example needs a POSIX shell and `cat`.

```sh
xt run -t guest --need runtime:container --need cap:offline \
  --fetch result.txt -- 'printf "%s\n" "$XT_RUN" > result.txt && cat result.txt'
```

| Input | What the guest gets |
| --- | --- |
| Default | A new checkout of the parentless snapshot, including working changes. The command starts in the matching subdirectory. |
| `--ref HEAD` | The committed tree even if the host has edits. Set `tree = "committed"` to require committed input on this target. |
| `--files` | Only the [selected files](../README.md#running-with-selected-files) in a separate snapshot. |
| `--no-source` | An empty working directory. The image's installed tools and files remain available. |

The guest root is read-only. The run has a writable `/xt/src`, an empty `/xt/cache` and a temporary `/tmp`. The original repository, state directory, engine socket and host home are never mounted. The image supplies the shell and installed tools. No host tool probe can satisfy a guest tool requirement. Use image tags you have checked, such as `tags = ["compiler=18"]`.

The optional `setup` runs at the snapshot root. It can write shell assignments to `$XT_ENV` for the command. Only declared variables and Crosstown's run metadata are added to the image environment. Keep credentials out of arguments, environment exports, images and source. This target does not support keychain delivery, terminals, reusable leases, cache reuse or automatic shim movement. The client streams both output channels and collects results after the guest exits. Fetched files cannot overwrite existing files or follow symlinks. The fetch limit is 2,048 files and 256 MiB.

## Placement and network

Containers and in-place commands share admission accounting on this computer. Their slot limits remain separate. On a guest with the [cgroup v2 counters](https://docs.kernel.org/admin-guide/cgroup-v2.html), the launcher reads `memory.peak` and CPU time after the command. The next admission can use recent measurements for the same target, workspace, command and image. Unknown measurements keep the conservative first-run rule. Guest telemetry is a scheduling hint from a trusted workload. The engine or its Linux VM can impose tighter limits than the host reports.

With `egress = []`, the [none network](https://docs.docker.com/engine/network/drivers/none/) leaves only loopback. On a local container target only, omit the setting to use the engine bridge network. A nonempty list is refused. An [external executor](external-executors.md#outbound-network-policy) can support individual hosts. Use `--need cap:offline` to keep automatic placement on targets with no outbound connections. Add `--need trust:own` to keep the job on a machine you own.

## Local recovery

Crosstown creates a stopped container, verifies its identity, mount, network, unprivileged user and process restrictions, then attaches once. A client disconnect tells a separate supervisor to stop the job. It checks the engine, immutable container ID, random name and claim before [removing the container and anonymous volumes](https://docs.docker.com/reference/cli/docker/container/rm/). A lost creation reply only permits looking up that claim for cleanup. Neither an uncertain start nor a lost reply triggers a second launch.

If cleanup is uncertain the slot stays occupied. Restore access to the original daemon and use `xt cancel RUN` for that run, or `xt sweep guest` for orphaned runs recorded under that target. The sweep skips live owners and refuses foreign claims. `xt record RUN` includes the verified image, network mode, command exit when known and removal evidence. The signed record omits the socket path and ownership claim.

Use this with your own trusted workloads. A container shares an engine and kernel with other jobs. It does not meet the VM isolation requirement for lending a machine.
