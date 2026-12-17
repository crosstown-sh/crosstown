# Crosstown desktop preview

The [traffic light](../assets/Crosstown.icon/Assets/signal.svg) identifies the workspace, browser tab and app. The macOS menu uses a monochrome version that follows the system tint.

<img alt="Light app icon" src="images/icon-light.png" width="96"> <img alt="Dark app icon" src="images/icon-dark.png" width="96">

Open [Crosstown.icon](../assets/Crosstown.icon) in Icon Composer to adjust the appearance. Run `sh tray/render-icons.sh` with Xcode 26 selected on macOS after changing the design. This rebuilds the layered catalog, the legacy icon and both previews. Packaging uses the checked-in resources and requires no icon tools.

The native menu uses [tray-icon](https://docs.rs/tray-icon/0.28.0/tray_icon/) and [notify-rust](https://docs.rs/notify-rust/4.19.0/notify_rust/). Open the [workspace](console.md) for run details, setup and spending decisions. The tray and browser read the same local API. No hosted service is required.

Choose **Connections…** to [discover, add, test, edit and disconnect providers](connections.md) with member access. This can run configured helpers, inspect worker inventories and use local credentials. Keep this link private. **Refresh billing…** opens a separate usage review for configured accounts with supported reconciliation. The desktop process may have different credentials from a terminal.

## Install the Mac app

For a release, use `brew install --cask crosstown-sh/tap/crosstown` or the install script. [Install](../README.md#install) and [Remove Crosstown](../README.md#remove-crosstown) cover both. The steps below install a ZIP by hand.

A separate Intel Mac build from [Build all four desktop archives](#build-all-four-desktop-archives) also runs under Rosetta for local testing. It has an ad hoc signature. Keep the signed Apple Silicon download separate.

The Apple Silicon preview ZIP contains **Crosstown.app** with the menu, dashboard, `xt` and `xtd`. It needs no Rust installation. Choose `Crosstown-0.1.0-macOS-arm64.zip` for the private Developer ID build signed by TINY TIGER STUDIO LIMITED and notarised by Apple. Its SHA-256 is `cf499b43d32b0edfa606549d63472dc9b33faf87fcb032852091cf0936228ce4`. The separate `-preview.zip` build uses an ad hoc signature. Keep macOS protections enabled.

1. Unzip a trusted preview and move **Crosstown.app** into **Applications**. Keep older copies in place until their jobs finish.
2. Launch Crosstown and open **Connections** from the traffic light menu. On a new workspace, choose **This computer**, name it `here`, choose two slots and automatic placement, review and save. On the older notarised build, use **Workspace setup and shims** and **Add target** instead.
3. Use **Open workspace** for the live queue and output. For terminal use, choose **Copy Terminal setup for xt**, paste into a new shell and press Return. It sets the path for this shell using the app’s location. Check `xt targets` before sending work.

Finder uses your default workspace. Terminal-specific configuration overrides only apply when the app inherits them. Launching the app leaves CLI links, shell profiles and services unchanged. To remove the app, first stop any login service or shims you enabled from it. Quit the app and move the bundle to the Trash. The queue, settings and run history remain separate.

## Install the Linux app

For a release, `curl -fsSL https://crosstown.sh/install | sh` checks the signed checksums and makes a managed installation with an **Updates** menu. [Remove Crosstown](../README.md#remove-crosstown) covers removal. The steps below install an archive by hand.

Check `uname -m` and choose ARM64 for `aarch64` or x86-64 for `x86_64`. Obtain the corresponding portable preview from a trusted source. These private Linux archives are unsigned. Compare the archive digest with an independent trusted copy before extraction. Do not extract over another installation.

1. Extract into a new directory you control. Keep `Crosstown/bin` and `Crosstown/libexec` together. No root access, package manager or compiler is needed.
2. Open a new Bash terminal in the extracted `Crosstown` directory. Run `sha256sum -c SHA256SUMS`. Stop on any error. Then run `export PATH="$PWD/bin:$PATH"` and `xt --version`.
3. If you have no targets, use `xt connect local --name here --set slots=2 --set placement=automatic` or `xt add here --local --slots 2` on older installations. Check `xt targets` and try `xt run -t here --no-source -- 'echo hello'`. Use a machine with Git for normal project runs.
4. Run `xt-tray` on your desktop. For browser access alone, use `xt ui` for a read-only dashboard or `xt ui --connections` to set up a target. Keep the link private. The tray needs a compatible desktop host as described under [Platforms](#platforms).
5. For SSH, the matching helper for the other Linux architecture is in `libexec/crosstown`. Review `xt doctor --ssh --offline` before sending work. A target's explicit `xtd_path` still takes priority. The extra helper is a data file with mode `0644`. If extraction used a restrictive umask, verify its checksum and restore that mode before using it.

To remove the portable preview, finish jobs, remove login services and shims enabled from this installation, and quit the tray. Delete only that extracted directory. The workspace remains separate. The receipt-based installer below is a different developer workflow.

## Updates

A [managed desktop installation](updates.md#update-the-whole-desktop-app) includes **Updates → Check for updates**. Review the build number before installing. Quit and reopen the app under `current` after the switch. An existing local queue keeps running until its next normal restart. The tray cannot install an offer that changed after review. Portable installations, demo mode and remote console links have no update menu.

## Terminal link

The Connections builds have an optional **Terminal link** menu. The earlier notarised Mac ZIP predates this feature. Move the app to a permanent location before linking. Choose **Link xt in ~/.local/bin** or run `xt-tray --link-xt` from this installation. Only `xt` gets a link. It finds `xtd` alongside the actual client.

Check `command -v xt` in a fresh shell. The link works if `~/.local/bin` is on PATH ahead of any other copy. The app leaves shell profiles alone. It refuses to replace another file or a dangling link. It also checks that `.local` and `bin` are directories owned by the home directory owner without group or world write access.

Before moving or deleting this installation, choose **Remove this xt link** or run `xt-tray --unlink-xt` from the same copy. Unlinking checks that the shortcut still points here. Existing settings, logs and jobs stay in place.

## Build all four desktop archives

On a Mac, use Bash, Python 3.11 or later, Rust with both Mac targets and the Linux toolchains described below. The build uses `shasum`, `unzip` and `tar`. Use a fresh output directory and keep the source tree unchanged through all stages.

~~~sh
out=target/candidates/desktop-trial
bash scripts/package-desktop.sh all "$out"
bash scripts/package-desktop.sh verify "$out"
~~~

For separate stages run `workers` first, then `macos` and `linux`, then `verify` with the same output path. Both packagers use the worker files in `$out/workers`. The Mac archives embed both. Each Linux archive contains the worker for the other architecture alongside its own native programs. Verification compares those embedded copies byte for byte with the inputs. The first verification records the four archive digests in `SHA256SUMS`. Subsequent runs check that file. Keep a trusted copy separately.

`XT_LINUX_TARGET_DIR` selects a separate Cargo build cache for Linux. With locally extracted Rust standard libraries, set `XT_MUSL_COMPONENTS` to an absolute directory without spaces containing `rust-std-<version>-<triple>/rust-std-<triple>/lib/rustlib/<triple>` for both musl triples. This selects Rust’s bundled linker and LLVM’s Clang, archiver and ranlib. Override `XT_LLVM_BIN` if these tools live outside `/opt/homebrew/opt/llvm/bin`. Use `CARGO_NET_OFFLINE=true` when dependencies are cached.

If the Linux linker reports missing symbols from `ring` after switching archivers, check that the cached `libring_core*.a` files contain object files with `llvm-ar t`. A cache created with a Mac-only archiver can contain empty archives. Select a fresh `XT_LINUX_TARGET_DIR` before rebuilding with the LLVM tools. Keep the same compiler settings for the worker and Linux app stages.

The script creates ad hoc signed Mac and unsigned Linux packages. It performs no installation, notarisation or publication.

## Package the Linux preview

Use Python 3.11 or newer and a Rust toolchain with the two Linux musl targets and their C linkers. Build both workers from the same revision into an isolated directory first. Keep those inputs separate while building both archives.

~~~sh
cargo build --locked --release --bin xtd --target-dir target/workers --target aarch64-unknown-linux-musl
cargo build --locked --release --bin xtd --target-dir target/workers --target x86_64-unknown-linux-musl
python3 tray/linux.py arm64 --worker target/workers/x86_64-unknown-linux-musl/release/xtd target/Crosstown-0.1.0-linux-arm64-preview.tar.gz
python3 tray/linux.py x64 --worker target/workers/aarch64-unknown-linux-musl/release/xtd target/Crosstown-0.1.0-linux-x64-preview.tar.gz
~~~

The packager rebuilds the tools with the other worker’s digest, checks the executable headers, includes per-file checksums and verifies the archive before writing to a new path. On the matching Linux architecture in a disposable environment with Bash, verify a trusted archive using `sh tests/standalone-linux.sh 0.1.0 arm64 < ARCHIVE.tar.gz` or substitute `x64`. The test uses a temporary extraction and alters only the temporary helper to test rejection.

## Package the Apple Silicon preview

The Mac packager compiles the client, helper and tray. To include Linux SSH workers, supply the corresponding release builds of `xtd` from the same source revision. Adjust the paths to your build directories. With Python 3.11 or newer, use a fresh output name and run this from the checkout.

~~~sh
python3 tray/macos.py target/Crosstown-0.1.0-macOS-arm64-preview.zip \
  --worker linux-arm64=target/aarch64-unknown-linux-musl/release/xtd \
  --worker linux-x64=target/x86_64-unknown-linux-musl/release/xtd
~~~

For an Intel Mac build on Apple Silicon, add the matching Rust target and choose `--arch x64`. Use a Mac with Rosetta available to run the checks, or run them on an Intel Mac. An Intel build has a single `x86_64` slice in each executable. The Apple Silicon build uses `arm64`. Mixing them fails the bundle check. This also keeps the SSH helper’s platform unambiguous when copied to another host.

~~~sh
rustup target add x86_64-apple-darwin
python3 tray/macos.py --arch x64 target/Crosstown-0.1.0-macOS-x64-preview.zip \
  --worker linux-arm64=target/aarch64-unknown-linux-musl/release/xtd \
  --worker linux-x64=target/x86_64-unknown-linux-musl/release/xtd
~~~

The packager checks the Linux architecture and build record, then compiles each worker’s length and SHA-256 into the Mac tools. The app checks the worker before use. You can omit both flags for a Mac-only build. An explicit `xtd_path` still takes priority. Use `xt doctor --ssh --offline --json` to check declared platforms without contacting a host.

Use the corresponding ZIP and its own SHA-256 for each architecture in the signing steps. Xcode archive preparation reads the architecture from the checked bundle. The export comparison rejects a changed architecture before normalising signatures.

The packager signs the nested tools first, signs the app, creates a ZIP and verifies architecture, bundled versions and signatures again after extraction. For an authorised release build, `--identity` selects a Developer ID Application identity. That option requests a timestamp. The script never submits to Apple or publishes a release. Notarisation, stapling, rebuilding the archive from the stapled bundle and a fresh-machine launch test are separate release steps.

### Sign and notarise a direct download with Xcode

Crosstown uses Cargo for compilation. For direct distribution, choose the paid Apple Developer Program team that should be named on the signature. The Personal Team in Xcode is for development.

#### Xcode Organizer and cloud signing

On an organisation team the Account Holder can [enable cloud-managed Developer ID access for an Admin](https://developer.apple.com/help/account/certificates/create-developer-id-certificates/). Check the user’s additional permissions under **App Store Connect → Users and Access**. This requires access to Certificates, Identifiers & Profiles. Apple Distribution and Developer ID have separate permissions. The local identity check below cannot detect a [cloud-managed certificate](https://developer.apple.com/help/account/certificates/cloud-managed-certificates/).

To open a tested preview in Xcode Organizer, set `preview` to the trusted ZIP and `digest` to its approved SHA-256 from the release record. Set `team` to the publisher’s ten-character Apple Team ID from Membership details. The archive command checks the digest, ZIP layout, bundle signature, tools and Linux workers. It records the team for Organizer in a separate archive without compiling, signing or uploading.

~~~sh
python3 -B tray/notarize.py "$preview" --sha256 "$digest" \
  --team "$team" --xcode-archive target/Crosstown.xcarchive
~~~

Open `target/Crosstown.xcarchive` in Xcode. In Organizer choose **Distribute App** and the direct distribution or Developer ID workflow. Select the intended organisation and automatic signing. Review the signing summary and destination before authorising any upload. [Apple’s Organizer workflow](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution) can submit to the notary service and staple the ticket. After acceptance export the app with its ticket. Verify the team and all three executables, validate the ticket and run `syspolicy_check distribution` on the exported app. A local archive export alone does not prove signing or notarisation. No one needs to share an Apple password or signing key.

After exporting an accepted and stapled app, use the same trusted preview and digest to make the final download. Set `team` to the expected ten-character Team ID and `exported` to the full path of the exported `Crosstown.app`. Choose a fresh ZIP filename.

~~~sh
python3 -B tray/notarize.py "$preview" --sha256 "$digest" --team "$team" \
  --package-export "$exported" target/Crosstown-macOS-arm64.zip
~~~

The packager works on copies. It equalises signature storage on disposable copies of the Mach-O files before removing their signatures, then compares the unsigned executable bytes, resources and bundled workers with the approved preview. It checks Developer ID signatures, timestamps and the ticket, then extracts the final ZIP and repeats verification with the system distribution check. A plain local export fails the release checks.

#### Local Developer ID signing

On a release Mac with Xcode installed and selected, the Account Holder can create a [Developer ID Application certificate](https://developer.apple.com/help/account/certificates/create-developer-id-certificates) under **Xcode → Settings → Apple Accounts → Team → Manage Certificates**. Reuse an existing valid identity and its private key when available. `security find-identity -v -p codesigning` lists local identities.

Run `python3 tray/macos.py --check-signing` to find the selected Xcode tools and check for a valid local Developer ID Application identity with its private key. If there are several, pass `--identity` with a Team ID or an exact certificate fingerprint. An Apple Development certificate alone will fail the check. This step does not build, sign, upload or test notarisation credentials.

For a tested preview, set `preview` and `digest` as above. This signs the app and its tools from a verified copy of that ZIP. Supply the exact expected Team ID. Use a new output filename. Skip the rebuild below when using this path.

~~~sh
team=ABCDE12345
candidate=target/Crosstown-candidate.zip
python3 -B tray/notarize.py "$preview" --sha256 "$digest" \
  --team "$team" --sign-preview "$candidate"
python3 -B tray/notarize.py "$candidate" --team "$team"
~~~

For a new build, use a trusted checkout and trusted builds only. Replace the example Team ID and paths with the release inputs. The packager asks Apple for secure timestamps. The second command checks the resulting candidate without submitting it.

~~~sh
team=ABCDE12345
candidate=target/Crosstown-candidate.zip
python3 tray/macos.py "$candidate" --identity "$team" \
  --worker linux-arm64=target/aarch64-unknown-linux-musl/release/xtd \
  --worker linux-x64=target/x86_64-unknown-linux-musl/release/xtd
python3 tray/notarize.py "$candidate" --team "$team"
~~~

When several identities match, give `--identity` the exact fingerprint. The check verifies the Developer ID certificate class, team, bundle identifiers, hardened runtime and timestamps on the app and both CLI tools. A preview signature fails the release check.

Follow [Apple’s notarisation workflow](https://developer.apple.com/documentation/security/customizing-the-notarization-workflow). Create a dedicated Keychain profile once with `xcrun notarytool store-credentials crosstown-notary`. Use the interactive prompts on the Mac. Keep passwords and API keys out of shell history, chat and the repository.

**Only after release approval**, submit the candidate to Apple. Keep the submission ID. The command waits up to 30 minutes. If interrupted, check `xcrun notarytool info ID --keychain-profile crosstown-notary`. Use `notarytool log` for rejected submissions. A timeout can leave Apple processing the archive.

~~~sh
python3 tray/notarize.py "$candidate" --team "$team" --submit crosstown-notary
~~~

Once accepted, use the same candidate to fetch the ticket and produce a separate ZIP. The tool staples the app, extracts the final archive, rechecks signing and workers, verifies the ticket and runs `syspolicy_check distribution`. It refuses to overwrite an existing destination. Test this final ZIP as a fresh download on another Mac before publishing. These tools never publish a release.

~~~sh
python3 tray/notarize.py "$candidate" --team "$team" --staple target/Crosstown-macOS-arm64.zip
~~~

## Try the menu on macOS or Linux

Build from the checkout with Rust and Python 3. Use an empty directory to keep the trial separate from any installed client.

~~~sh
cargo build --locked --release -j 1 --target-dir target/standalone-check --bins
cargo build --locked --release -j 1 --manifest-path tray/Cargo.toml --target-dir tray/target
trial=$(mktemp -d)
python3 tray/package.py install --into "$trial"
app="$trial/Crosstown.app/Contents/MacOS"  # macOS
# app="$trial/Crosstown"                   # Linux
"$app/xt-tray" --demo --check
"$app/xt-tray" --demo
~~~

The first command after packaging prints a menu preview. The second opens the native menu with a sample queue. Select a run to see its detail panel. **Quit Crosstown** ends the demo.

For a separate, empty workspace run the following in the same shell.

~~~sh
XT_STATE_DIR="$trial/state" XT_CONFIG="$trial/targets.toml" "$app/xt-tray"
~~~

Use **Workspace setup and shims** to add a target or review interception. The switch appears while setup is active and this installation owns the links. See the [setup panel](images/shim-review.png) and [phone view](images/shim-phone.png). A change affects future invocations in every shell using that directory. Inspect the route list before enabling it, especially if a command can send source to another machine. A changed revision requires a fresh review.

Choose [**Local queue at login…**](console.md#start-the-queue-at-login) for a separate review and explicit installation or removal. The shim review still provides a terminal command to preview the [service definition](../README.md#running-the-local-queue-at-login). Only register a service after choosing permanent paths for the bundle, state and configuration. A normal tray launch leaves services and shell profiles unchanged.

To verify console permissions and lifetime with the staged binaries, run these tests from the checkout. They create separate temporary configurations. The second command needs loopback access.

~~~sh
cargo test --locked -j 1 --manifest-path tray/Cargo.toml
XT_TEST_BINS="$app" cargo test --locked -j 1 --manifest-path tray/Cargo.toml -- --ignored --test-threads=1
~~~

## How the menu works

- **Running here** uses the target's `in_place` capability. **Running elsewhere** shows the destination. A joined caller shares an existing run. Interrupted owners are counted separately.
- **Targets** shows slot capacity, holds and reported free memory. When a slot is free, the menu shows any nonzero [startup estimate](../README.md#choosing-between-available-targets). A billing minimum appears next to the target and on its review link. A [shared worker](worker-queue.md#reading-a-shared-queue) also reports waiting requests and slots offered for handoff. A draining worker is closed to new tickets. A machine waiting for [its UTC hours, mains power or an idle console](../README.md#waiting-for-mains-power-or-an-idle-console) shows the reason in place of its free slot count. An owned worker without a capacity reading from the last 30 seconds shows as unknown. Failed checks show a [reason](console.md#inspect-a-target) until a new check succeeds. **Sessions** lists named active leases. A submenu shows up to 16 entries and links to the workspace for the full list.
- **N new machines on your tailnet…** appears when the workspace finds machines on your tailnet that aren't targets yet. It opens [the machine finder](connections.md#find-machines-on-your-tailnet) in Connections. The workspace reads the tailnet at most every five minutes and never connects to the machines in the background. Without member access, the menu shows the count without a link.
- **Check targets** opens a separate [workspace session for checking owned machines](console.md#check-a-target). Review the destination in the browser before connecting. This session can use your SSH agent, install a helper and sync signed rosters. The menu never starts a check automatically.
- **Oracle compute** shows the remaining budget and estimated charge in each configured tenancy’s currency. A list price label indicates no allowance credit was applied. Open the workspace for the last reading and separate CPU and memory totals.
- **Spending requests** opens the selected run. A notification contains a count and a review action. Check the current quote and minimum billing period in the workspace before approving or denying it. Opening or dismissing a notification makes no decision. Notification delivery and buttons depend on desktop settings.
- The menu polls about every three seconds. A failed read shows an offline menu. Each Connections, setup, billing, login queue, target check or approval console started by the tray ends after ten minutes without use. Typing, clicking or scrolling in its visible workspace tab counts as use, as does any change made through it or a shim switch in the menu. An open tab that nobody touches does not. The workspace footer counts down the remaining idle time. A session in use has no other time limit. **End admin sessions** closes these sessions at once. Closing a tab alone leaves its console active until it times out. Quit closes all owned consoles. Jobs keep running.

On macOS and Linux the app normally starts a read-only `xt ui` from beside the tray executable. Keep that directory private and use a trusted default browser. Browser launchers, extensions and other processes under your login may see private links. Do not paste them into shell commands or share them. See the [threat model](threat-model.md#browser-page-or-leaked-console-link).

## Platforms

- **macOS** packages a menu-bar app with a monochrome mark and no Dock window. Launching the bundle from Finder uses the login environment. Use the terminal with the trial paths above to avoid opening your normal configuration.
- **Linux** uses StatusNotifierItem over D-Bus. The app checks for a host with `/usr/bin/gdbus` when available. Without one, it announces the fallback, opens the workspace and keeps listening for spending requests. Launch from a terminal so Ctrl-C is available if notification actions are unavailable.
- On a Linux x86-64 host with the dedicated [worker](installed-worker.md#pause-lending-and-reclaim-this-computer) installed, open **Lend this computer** and **Check lending status**. Reopen the menu within one minute. **Pause and reclaim lent VMs** rejects queued loans and starts handback for running guests. **Resume lending when idle** keeps the configured limits. The menu withholds resume during maintenance. These actions run the local worker control command and may prompt for system authorization. No privileged operation runs on refresh or through `--connect`. Earlier portable archives predate this control.
- **Windows** has a [portable workspace client](#windows-workspace-client) with a masked connection dialog. A trusted launcher can also supply the private link on standard input with `--connect`.

On any platform, `--connect` accepts only `http://127.0.0.1:PORT/#TOKEN` and does not start or stop a console. The attached session retains its existing permissions and lifetime. End it with its original owner. The tray does not establish a tunnel or pair machines.

## Windows workspace client

The x64 ZIP contains the client alone. It needs a trusted `xt ui` console already reachable on Windows at the exact IPv4 loopback address it prints. For example, try `xt ui --demo` in a trusted Linux environment with working localhost forwarding. Keep the console running. Do not expose it on the network.

1. Check the ZIP digest against a trusted source. The test package is unsigned. Extract it into a private folder.
2. Double-click `Crosstown\xt-tray.exe` and paste the entire private link into **Private console link**. Choose **Connect**. The client checks the console before creating the menu. It keeps the key in memory for the session. Avoid synced clipboards and clear the clipboard after pasting.
3. Open the traffic light in the notification area. Check the demo run, queue and targets. **Open demo workspace** opens the same console in your browser.
4. Choose **Quit Crosstown**. End the console with its original owner. To update or remove this portable copy, replace or delete the extracted folder after quitting.

For a real workspace use `xt ui`. Use a member account without `XT_KEY`. The Windows client cannot install a worker or start an administrative session. A launcher may pass the link through standard input with `--connect --check` for a text preview. Never put the link in an argument.

### Build and test the Windows client

From a Visual Studio developer shell with the Windows SDK, build the tray with `cargo build --locked --release --manifest-path tray/Cargo.toml`. For the cross-built ZIP, use a Unix host with LLVM, Python 3.11 or newer and the pinned Rust toolchain. Set `XT_LLVM_BIN` to the directory containing the LLVM tools. The script expects the Windows GNU standard library and MinGW objects under the Rust sysroot. For an isolated sysroot, merge the `lib` trees from the matching, checksum-verified `rust-std` and `rust-mingw` components for `x86_64-pc-windows-gnu` into an empty directory and set `XT_WINDOWS_SYSROOT` to its absolute path.

~~~sh
bash scripts/package-windows.sh target/windows-trial
~~~

On a Windows desktop, point `XT_TEST_TRAY` at the extracted executable and run the [attachment tests](../tray/tests/attached.rs) from the checkout. A separately compiled `attached-*.exe` test binary accepts the same flags if Rust is unavailable.

~~~powershell
$env:XT_TEST_TRAY = (Resolve-Path .\Crosstown\xt-tray.exe).Path
cargo test --locked --manifest-path tray/Cargo.toml --test attached -- --include-ignored --test-threads=1
~~~

The tests use a disposable loopback fixture. They check the masked field and cancellation, menu creation, authenticated snapshots, invalid links, agent credentials, redirects and refusal of the demo test on a real workspace. Follow with the interactive steps above.

## Remove a trial

Remove the [terminal link](#terminal-link) if enabled. Quit the menu. Remove any login service **before** removing its binaries, using the same installation and environment. Remove the shim directory from PATH in shells that use this copy. Keep the binaries until jobs that depend on them are finished.

~~~sh
python3 tray/package.py uninstall --into "$trial"
~~~

Use the same parent directory passed to install. The script checks the known layout and file hashes before removing its bundle. It refuses extra files, modified executables and replacement symlinks. It preserves configuration, keys, shims and history outside the bundle. The package is an unsigned local build. [Signed updates](updates.md) run in a separate installation of `xt` and `xtd`. They leave this bundle and its receipt untouched. Production distribution, [signed desktop update trials](updates.md#update-the-whole-desktop-app) and real Linux and Windows desktop trials remain open.

## Repeat the checks

~~~sh
cargo build --locked -j 1 --bins
cargo test --locked --manifest-path tray/Cargo.toml -j 1 -- --include-ignored --test-threads=1
cargo clippy --locked --manifest-path tray/Cargo.toml -j 1 --all-targets -- -D warnings
python3 -B -m unittest discover -s tray -p 'test_*.py'
"$app/xt-tray" --demo --smoke
~~~

The Python tests cover installation, packaging, identity selection, notarisation and stapling with simulated Apple responses. For the packaged Mac client and Linux helpers, run the [OpenSSH trial](#mac-to-linux-over-openssh).

The ignored tests run real disposable consoles over loopback. The last command briefly displays the native demo menu on a supported desktop and exits.

To check the browser handoff with the [optional browser test dependencies](../CONTRIBUTING.md#release-build-and-browser-trials), stage a fresh bundle and run both pilots. The console pilot checks the pending menu against a real spending request with a rejecting loopback provider.

~~~sh
export XT_TEST_DESKTOP="$(mktemp -d)"
python3 tray/package.py install --into "$XT_TEST_DESKTOP"
node tests/standalone-workspace.mjs --desktop
node tests/standalone-console.mjs --desktop
~~~

### Mac to Linux over OpenSSH

Use a trusted extracted Mac app with bundled Linux helpers, Python 3.11 or later, Rust installed via rustup, Git, OpenSSH and a running local Docker engine. The [test](../tests/standalone-desktop-ssh.py) needs a trusted cached Alpine image with Bash. Supply a tar of signed Alpine packages matching that image and architecture. This example fetches the package set once from Alpine’s repositories. Use the same cached image for both steps.

~~~sh
image=postgres:16-alpine
socket="$HOME/.docker/run/docker.sock"
trial=$(mktemp -d)
docker --host "unix://$socket" run --rm --pull=never --read-only --user 65534:65534 \
  --cap-drop ALL --security-opt no-new-privileges --memory 820m --cpus 1 --pids-limit 32 \
  --tmpfs /tmp:nosuid,nodev,size=650m,mode=1777 --workdir /tmp --entrypoint /bin/sh "$image" \
  -ec 'apk --no-cache fetch --recursive git openssh-server tar rust cargo gcc musl-dev >&2; tar cf - *.apk' \
  > "$trial/packages.tar"
python3 tests/standalone-desktop-ssh.py --docker-socket "$socket" --image "$image" \
  --packages "$trial/packages.tar" --xt /Applications/Crosstown.app/Contents/MacOS/xt
~~~

The test uses disposable client and host keys, a pinned host key, a temporary repository and private queue state. It installs the packages offline and runs the container without networking, published ports or host mounts. It removes its own container on exit. The package tar remains available for repeat runs. Pass `--runtime-dir` to exercise the same private tmpfs checks inside the disposable container.
