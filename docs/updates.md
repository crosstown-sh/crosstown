# Signed updates for the desktop app, xt and xtd

A managed installation keeps the client and its worker together on macOS or Linux. Start with a trusted copy of `xt`, a release directory or HTTPS URL, and the publisher's Ed25519 public key verified separately. This checkout includes tools for running your own channel. Crosstown's own releases publish a `desktop` channel on GitHub Releases, signed with the key pinned in the [install script](../site/install.sh). See [releasing.md](releasing.md).

The default is manual updates. Your existing binaries, PATH, shims, service registration and desktop app stay where they are. Choose a new directory on a local filesystem under a parent only you can change. Each installation belongs to one account.

## Try a release locally

Build both binaries for this machine. This example keeps the feed, disposable publisher key and installation in a private temporary directory. It makes no service changes. Keep the seed outside the feed.

```sh
cargo build --locked --release --bins --target-dir target/standalone-check
bin="$PWD/target/standalone-check/release"
trial=$(mktemp -d)
mkdir "$trial/feed"
openssl rand 32 > "$trial/seed"
key=$("$bin/xt" update public-key < "$trial/seed")
version=$("$bin/xt" --version | cut -d ' ' -f 2)
"$bin/xt" update publish --from "$bin" --into "$trial/feed" \
  --release "$version" --sequence 1 < "$trial/seed"

root="$trial/tools"
"$bin/xt" update install --root "$root" --source "$trial/feed" --key "$key"
"$root/current/xt" --version
"$root/current/xt" update status --root "$root"
```

Use a dedicated release key for real installations. The signing commands read exactly 32 binary seed bytes on standard input. Keep that key on the publisher's side. Never reuse a device, admin or agent key. The public pin is 64 lowercase hexadecimal characters.

## Update the whole desktop app

A managed desktop installation has an **Updates** menu. Choose **Check for updates**. When a build is available, review its version and build number, then choose **Install**. If the offer changes, check again to review its replacement. The client, worker, tray, app resources and bundled Linux workers switch together. Running processes keep their original files. Quit the old tray and reopen the app through `current` to pick up the new version.

The managed terminal link and new shims follow `current`. Remove an older installation’s link from that installation before linking the managed copy. Existing unmanaged links and login services stay where they are. Use `xt update location` from a managed client to print its installation root, stable program directory and running build number. The `bin` path in `xt update status --root "$root"` identifies the active program directory. A deferred first install has no active directory yet.

### Prepare a desktop feed

Use the application directory extracted from a trusted package for the publisher’s OS and architecture. Keep the publisher seed outside the feed and distribute the public key independently. Publishing runs the verified programs locally. Check the source and package digest first.

```sh
xt update publish --desktop --from "$app" --into "$feed" \
  --channel desktop --release 0.1.0 --sequence 1 < "$seed"
```

On macOS, `app` points at `Crosstown.app` with its stapled ticket. Distribution builds must pass Developer ID checks for the app and both helpers, with one team, hardened runtime and timestamps. The updater preserves the signing team across upgrades. Ad hoc development builds work only from a local directory. Check notarisation separately before distribution. On Linux, `app` points at the extracted `Crosstown` directory including `bin`, `libexec`, the readme and checksum list. The release signature authenticates those files.

Publish without `--worker` because the app supplies its own. An unsupported older program, unexpected file, symbolic link, invalid signature or unsuccessful self-check prevents the new manifest from replacing the previous one. Upload the manifest last when hosting over HTTPS.

### Install a managed app

Use a trusted current `xt`, the publisher’s independently verified public key and a new installation directory. The same command works with a local feed or an HTTPS directory. The channel name must match the publisher’s.

```sh
xt update install --desktop --root "$root" --source "$feed" --key "$key" --channel desktop
```

Open `"$root/current/Crosstown.app"` on macOS or run `"$root/current/Crosstown/bin/xt-tray"` on Linux. Set up terminal links, shims or the login queue from this copy. To install from the terminal after a review, use `xt update check --root "$root"` and pass its `offer_id` as `--expected` to `xt update apply --root "$root"`. The tray uses this same check. Use separate installation directories and channels for desktop and tools-only releases.

## Include SSH workers for other platforms

A Mac client can carry Linux workers in the same signed release. Build each `xtd` from the same sources as the local pair and test it on the intended OS and CPU. Use a single-architecture build per platform. The build records its target OS, architecture, worker protocol and package version. Inspect the record with `xtd --build-info` on a compatible host. The publisher reads it directly from the file without executing foreign code. Only publish binaries you have reviewed. The record identifies the build, while the signature covers its exact bytes.

With the trial variables above and a Rust cross-build toolchain already configured, publish the next generation. The two `--worker` arguments below illustrate a Mac publisher with Linux ARM64 and x64 workers. Include the platforms your fleet uses. The adjacent `xtd` already covers the client platform.

```sh
"$bin/xt" update publish --from "$bin" --into "$trial/feed" \
  --release "$version" --sequence 2 \
  --worker target/aarch64-unknown-linux-musl/release/xtd \
  --worker target/x86_64-unknown-linux-musl/release/xtd < "$trial/seed"
"$root/current/xt" update apply --root "$root"
"$root/current/xt" update status --root "$root"
```

Each entry in `active.workers` names a platform and contains its SHA-256 and length. For example, Linux `aarch64` builds appear as `linux-arm64` and Linux `x86_64` builds appear as `linux-x64`. Renaming a worker file does not change that platform. The installer checks all objects and their build records before starting either local program. A missing, damaged or incorrectly labelled worker keeps the previous generation active. A later update must retain all installed worker platforms. Publish a corrected release with a higher sequence if one was accidentally left out. To deliberately reduce platform coverage, use a separate installation.

Releases with no extra workers keep the original signing format. Older clients reject the new field. Upgrade those clients first using a release without extra workers or use a trusted current client to install the new release. Existing agents and jobs keep their own helper pins.

### Check a fleet before switching

Run the candidate client against your normal configuration. The first command reads the explicit `os` and `arch` on SSH targets without opening the state directory or contacting a worker. A missing platform is reported as unknown. Use the second command to get the actual platform with `uname -sm` over SSH. Neither command installs software, starts a job, checks CI credentials or settles a rental. The SSH transport can still prompt for host trust or run a configured wrapper.

```sh
"$root/current/xt" doctor --ssh --offline --json
"$root/current/xt" doctor --ssh
```

Check the list of target names as well as the failure count. A nonzero exit means at least one helper needs attention or the command could not run. `build_record` identifies a recent build. `header_only` is a weaker OS and CPU check for older 64-bit Linux and macOS executables. Custom wrappers without a build record may require a direct probe.

For a new SSH launch an explicit `xtd_path` always wins. Otherwise the client uses the local sibling for its own platform or a matching worker from its own signed generation. A copied client outside that installation cannot discover the signed catalogue. Host platform selection uses the SSH response, independently of job labels. A corrupt installed helper fails verification even when the remote machine already has a cached copy. Jobs do not contact the release feed.

Before allowing dispatch, run `xt targets --probe NAME` for each SSH target during an appropriate window. It can upload the helper. A cross-built helper has to answer the protocol with its own digest on the worker before the client transfers a snapshot. Confirm the expected platform, slot count and capacity. The offline checks cannot establish whether the host can execute that binary.

## Check and apply

```sh
"$root/current/xt" update check --root "$root"
"$root/current/xt" update apply --root "$root"
```

The commands print JSON. `active` describes what the next launch will use. `seen` describes the newest authenticated offer. `status` reads local metadata offline. `check` records the latest acceptable sequence without downloading programs. `apply` verifies the current pair or fetches, tests and activates the eligible update. An invalid offer or failed check exits nonzero. A busy directory means another operation holds the lock. Retry after it finishes.

Each installation draws one bucket from 0 through 99. A rollout of 10 reaches buckets 0 through 9. A deferred offer leaves the current pair in place. A first install outside the rollout has `active: null`. Use the original client to run `update apply` after the publisher increases the rollout. Do the same if the initial download was interrupted after setup wrote the installation settings.

Publish with an increasing `--sequence` for every change, including widening a rollout or refreshing the 14-day expiry. The default channel is `stable`. Use the same `--channel` at publish and install time. A publisher can start with `--rollout 0` and advance it up to 100. An older sequence or a different offer with a previously seen sequence is refused, including after a failed download. Package version strings identify the build. Only the signed sequence orders offers.

For HTTPS, serve the directory as static files. Upload all SHA-256 named objects before the channel's JSON file. Set `--source` to an HTTPS directory ending in `/`. The source accepts no URL credentials, queries or fragments. The client follows up to four redirects, each over HTTPS, and refuses plain HTTP at every hop. It sends no account tokens. GitHub Releases work as a feed: upload the manifest and objects as release assets and use `https://github.com/OWNER/REPO/releases/latest/download/` as the source. GitHub redirects each download to the newest release and then to its storage host. Crosstown's own releases use this layout, as described in [releasing.md](releasing.md). The server can see the caller's address, platform, channel and object requests. A local source must use an absolute path.

## Automatic checks

For long-term use choose a permanent install root. Invoke `current/xt` directly or add the installation's `current` directory to PATH. Set up new shims and [the login service](../README.md#running-the-local-queue-at-login) through this path. Review `xt setup xtd --print` before installing a login service. Existing shims or service definitions owned by another installation retain their original paths. Wait until the old queue is idle before switching an existing setup.

```sh
"$root/current/xt" update auto --root "$root" true
"$root/current/xt" update auto --root "$root" false
```

The first command enables automatic updates. The second disables them. You can also pass `--auto` at install time. Only the managed `xtd serve --persistent` checks automatically, at startup and every six hours. It reads the setting each time. Errors go to its stderr. The queue keeps running through a failed check. The on-demand daemon and regular jobs never poll the release feed.

A new command uses the activated pair. A running queue or job keeps its original processes. The login service uses the new worker at its next normal start. This mechanism does not stop running jobs, restart services, rewrite unmanaged apps or change SSH helpers for an existing run.

## Verification and recovery

* The client checks the signed channel, OS, architecture, protocol, validity window, release sequence, rollout and every object's length and hash. It limits manifests to 16 KiB and each executable to 128 MiB. Keep the machine clock accurate.
* Every file must pass verification before either local program runs. A temporary home and cleared environment keep the checks separate from normal client state. Both programs must report the advertised version. The worker must answer the supported protocol with its own SHA-256 digest. The client verifies both files again and atomically switches one relative `current` link.
* A failed candidate leaves the previous pair selected. Retry `apply` after restoring the signed objects. The last verified installation continues to run when the offer expires. For an intentional rollback, publish the known good build at a **higher sequence**. Use a trusted independent client if the current one is broken.
* Old generations remain under `releases/`. Budget disk space for the client and every included worker per generation. Retire an installation only after its jobs have finished, its login service has been removed and its shims and PATH no longer depend on it. Keep the separate state and configuration directories if you need the history.
* The pin trusts one signer to execute code as your account. The publisher can authorise an older build at a new sequence. There is no key rotation or threshold signing. A compromised key or local account requires recovery from an independently trusted copy with a new key and installation. A feed can withhold releases or replay a still-valid offer to a new installation. Protect the installation and its parent from changes by other accounts.

The [Update Framework specification](https://theupdateframework.github.io/specification/latest/) describes broader protections for release systems. This implementation uses its own single-key format. Platform distribution signing, macOS notarisation and a public channel are separate release work.
