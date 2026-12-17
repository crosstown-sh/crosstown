# Releasing Crosstown

A `v*` tag runs [the release workflow](../.github/workflows/release.yml). It builds every package on a matching GitHub-hosted runner, signs and notarises the Mac apps, signs the update feeds and `SHA256SUMS`, and saves everything as a **draft** GitHub release on `crosstown-sh/crosstown`. A person checks the draft and publishes it. Binaries live only on GitHub Releases, never in git.

## What a release contains

Every asset has a fixed name with no version in it, so `https://github.com/crosstown-sh/crosstown/releases/latest/download/NAME` always serves the newest published release. The version is in the tag and inside each package.

| Asset | What it is |
| --- | --- |
| `Crosstown-macOS-arm64.zip`, `Crosstown-macOS-x64.zip` | `Crosstown.app` for Apple silicon and Intel: tray, `xt`, `xtd`, both Linux workers and `Contents/Resources/Credits.txt`. Developer ID signed, notarised and stapled. One architecture per ZIP, because the updater and worker selection expect a single architecture. |
| `Crosstown-linux-arm64.tar.gz`, `Crosstown-linux-x64.tar.gz` | A `Crosstown` folder: static `bin/xt`, `bin/xtd`, `bin/xt-tray`, the worker for the other Linux CPU in `libexec/crosstown`, `README.txt`, `Credits.txt` and a per-file `SHA256SUMS`. |
| `SHA256SUMS` | SHA-256 of the four packages. |
| `SHA256SUMS.sig` | Raw Ed25519 signature over `crosstown/sha256sums/v1`, a zero byte, then `SHA256SUMS`. OpenSSL 3 checks it. |
| `SHA256SUMS.sshsig` | SSH signature over `SHA256SUMS` in namespace `crosstown-release`. `ssh-keygen -Y verify` checks it. |
| `desktop-macos-aarch64.json`, `desktop-macos-x86_64.json`, `desktop-linux-aarch64.json`, `desktop-linux-x86_64.json` | Signed [update manifests](updates.md) for the `desktop` channel, one per platform. |
| 64-character hexadecimal names | The update objects: each file in an app, named by its SHA-256. Platforms share identical files. |

`Credits.txt` holds Crosstown's MIT and Apache 2.0 licence texts, then the licences of the fonts, the Rust standard library, musl and every Rust crate compiled into that package. `tray/credits.py` builds it from `cargo metadata`, so packaging needs network access or the crate sources for every platform in the package already cached.

`xt update install --desktop --channel desktop --source https://github.com/crosstown-sh/crosstown/releases/latest/download/` works with this flat layout. GitHub answers each download with a redirect to the tagged release and another to `release-assets.githubusercontent.com`. The client follows up to four redirects, all over HTTPS, and sends no credentials. Integrity comes from the signatures and digests, not the host.

## The release key

One Ed25519 key signs both the update manifests and `SHA256SUMS`. It is the 32-byte seed that `xt update publish` reads. `scripts/release-key.py` makes both checksum signatures from the same seed with OpenSSL. The prefix on `SHA256SUMS.sig` and the SSH namespace keep these signatures apart from manifest signatures, which start with `crosstown/release/v1`.

The public key is pinned in two places:

* `site/install.sh`, in three forms of the same key: `release_key` (hex, for `xt update install --key`), `release_ssh_key` (for `ssh-keygen`) and `release_pem_key` (for OpenSSL). The site serves this file at `https://crosstown.sh/install`.
* Every managed installation, in its `install.json`, from the moment it is installed. Clients have no key rotation. A lost or replaced key means every installation from the script has to be reinstalled.

Two signature forms let a stock system check the list without running anything from the release: `ssh-keygen` 8.1 or later is on most desktops and on macOS, and OpenSSL 3 comes with `ca-certificates` on Debian and Ubuntu. Minimal containers may have neither. The script then stops and says which package to install.

## One-time setup

### 1. Make the release key

Do this on a trusted computer with OpenSSL 3, ideally offline. Keep the seed out of the checkout, shell history and chat.

~~~sh
umask 077
openssl rand 32 > crosstown-release.seed
python3 scripts/release-key.py public crosstown-release.seed
~~~

The last command prints the key's `hex`, `ssh` and `pem` forms. Pin the hex form in the install script and commit it:

~~~sh
python3 scripts/release-key.py pin HEX site/install.sh
python3 scripts/release-key.py pinned site/install.sh
~~~

Save two offline copies of the seed, such as a password manager vault and an encrypted drive. Base64 it for GitHub with `base64 < crosstown-release.seed`, then delete the working copy. The workflow refuses to run while `site/install.sh` has no key, and `release.sh assemble` refuses a seed that doesn't match the pinned key.

### 2. Create the repository and the release environment

Create the `crosstown-sh` organisation and the `crosstown-sh/crosstown` repository. Under **Settings → Environments**, create an environment named `release`. Limit its deployment branches and tags to the tag pattern `v*`. Add required reviewers if you want a person to approve each run before it can read the secrets.

Add these to the `release` environment.

| Kind | Name | Value |
| --- | --- | --- |
| Secret | `XT_RELEASE_SEED` | The base64 release seed from step 1. |
| Secret | `APPLE_DEVELOPER_ID_P12` | Base64 of a `.p12` export of the Developer ID Application certificate with its private key. |
| Secret | `APPLE_DEVELOPER_ID_P12_PASSWORD` | The password chosen for that export. |
| Secret | `APPLE_NOTARY_KEY_P8` | The text of an App Store Connect API key (`AuthKey_….p8`) with the Developer role. |
| Secret | `APPLE_NOTARY_KEY_ID` | That key's ID. |
| Secret | `APPLE_NOTARY_ISSUER_ID` | The issuer ID shown with App Store Connect API keys. |
| Variable | `APPLE_TEAM_ID` | The ten-character Team ID of TINY TIGER STUDIO LIMITED. |

The Account Holder can export the certificate from Keychain Access on the Mac that holds it: select the **Developer ID Application** identity with its key, choose **Export** and save a `.p12`. Create the API key under **App Store Connect → Users and Access → Integrations**. The workflow puts the certificate in a temporary keychain on the runner and deletes it at the end of the job.

The workflow uses `ubuntu-24.04`, `ubuntu-24.04-arm`, `macos-15` and `macos-15-intel` runners. All four are [standard GitHub-hosted runners](https://docs.github.com/en/actions/reference/runners/github-hosted-runners), which are free for a public repository and need no larger-runner plan.

### 3. Create the Homebrew tap

Create `crosstown-sh/homebrew-tap` with a `Casks` folder. After the first release is published, add `Casks/crosstown.rb` as described below. Users then run `brew install --cask crosstown-sh/tap/crosstown`.

### 4. Serve the install script

`site/install.sh` is copied into the site at build time. The Worker serves it at `/install` and `/install.sh` as `text/plain; charset=utf-8` with `cache-control: no-cache`. Deploy the site after the key is pinned. The command fails until the first release is published.

## Cut a release

1. Set the same version in `Cargo.toml` and `tray/Cargo.toml` and update `Cargo.lock` with `cargo update --workspace --offline` or a build. Commit.
2. Tag the commit and push the tag: `git tag v0.2.0 && git push origin v0.2.0`.
3. The workflow checks that the tag matches both versions and that a key is pinned. It builds the two Linux workers, then both Mac apps and both Linux archives from those same workers. Each package's own `xt` signs its update manifest on its own runner. The last job merges the feeds, writes and signs `SHA256SUMS`, checks both signatures and saves the draft release.

Every manifest in one run gets the same sequence, the UTC time of the run as `YYYYMMDDHHMM`. Sequences only have to increase, per channel and platform, so a later release always wins.

## Check the draft before publishing

A draft isn't reachable through `releases/latest/download`, so test it from a local copy.

1. Download every asset: `gh release download v0.2.0 --dir draft`.
2. Check the signature with the pinned key and the package digests:

   ~~~sh
   python3 scripts/release-key.py verify "$(python3 scripts/release-key.py pinned site/install.sh)" draft
   (cd draft && shasum -a 256 -c SHA256SUMS)
   ~~~

3. On a Mac, unzip each Mac app and check it: `spctl -a -vv -t exec Crosstown.app` names TINY TIGER STUDIO LIMITED as a notarised developer, and `xcrun stapler validate Crosstown.app` passes.
4. Install from the local copy with a throwaway home. Serve the folder at `latest/download` and point the feed at it:

   ~~~sh
   mkdir -p mirror/latest && ln -s "$PWD/draft" mirror/latest/download
   (cd mirror && python3 -m http.server 8765 --bind 127.0.0.1) &
   trial=$(mktemp -d)
   HOME=$trial XT_CONFIG=$trial/targets.toml XT_STATE_DIR=$trial/state \
     XT_INSTALL_BASE=http://127.0.0.1:8765 XT_INSTALL_FEED="$PWD/draft" sh site/install.sh
   HOME=$trial XT_CONFIG=$trial/targets.toml XT_STATE_DIR=$trial/state sh site/install.sh --uninstall --purge
   ~~~

   Do the same on Linux for each archive. Try the Mac app from Finder on a second Mac.
5. Read the release notes and the list of assets. There should be four packages, `SHA256SUMS` with both signatures, four `desktop-*.json` manifests and the objects they name.

Then publish the draft. `releases/latest/download` serves it at once. Update the tap:

~~~sh
python3 packaging/homebrew/cask.py 0.2.0 draft
cp packaging/homebrew/Casks/crosstown.rb ../homebrew-tap/Casks/crosstown.rb
~~~

Commit and push the tap. On a clean Mac, run `brew install --cask crosstown-sh/tap/crosstown` and `curl -fsSL https://crosstown.sh/install | sh` once each.

## Keep the feed fresh

A signed manifest expires 14 days after it was signed. After that, `xt update check` and the install script report an expired release until a newer manifest is published. Homebrew and manual installs don't read the manifests.

The [Refresh the update feed](../.github/workflows/refresh-feed.yml) workflow re-signs the latest published release every Monday. The scheduled run on `main` can't read the `release` environment, so it only starts the workflow again on the latest release's tag. That run uses the tag's own scripts. It checks `SHA256SUMS` against the key pinned in that tag's `site/install.sh` and checks each package against `SHA256SUMS`. Then it signs new manifests on each platform's runner with a higher sequence. Before replacing the four `desktop-*.json` assets, it checks that each manifest names only objects the release already has. Packages, objects and `SHA256SUMS` stay as published. A re-signed manifest at a higher sequence appears to clients as a new build of the same version.

* Run it at any time from **Actions → Refresh the update feed → Run workflow** on `main`.
* It works only for releases tagged after the workflow existed, because the tag run uses the tag's copy of it.
* If the `release` environment has required reviewers, someone has to approve each weekly run. Approve it within a week, or the manifests expire.
* A failed run leaves the published manifests in place. They stay valid until 14 days after the last successful signing, so there's a week to fix it.

To re-sign by hand instead, run the feed stage again for each platform on its own kind of computer, from the published packages, with a higher sequence. It reuses the same objects. Then replace the four manifests on the release with `gh release upload vX.Y.Z desktop-*.json --clobber`.

~~~sh
bash scripts/release.sh feed 0.2.0 linux-x64
~~~

Run that from a checkout of the tag with the published package in `target/release-0.2.0`. Set `XT_RELEASE_SEED_FILE` to a file with the seed.

## Build a release locally

`scripts/release.sh VERSION` runs every stage on an Apple Silicon Mac. It uses ad hoc code signing, never the Keychain, and never contacts Apple. Linux programs are cross-built with Rust's musl standard libraries and LLVM as described in [tray.md](tray.md#build-all-four-desktop-archives). Linux manifests are signed in a network-less container. Use a disposable seed outside the checkout.

~~~sh
trial=$(mktemp -d)
openssl rand 32 > "$trial/seed"
XT_RELEASE_ALLOW_DIRTY=1 XT_RELEASE_SEED_FILE="$trial/seed" XT_MUSL_COMPONENTS=/path/to/components \
  XT_BUILD_JOBS=8 bash scripts/release.sh 0.1.0
~~~

The assets land in `target/release-0.1.0`. Intermediate files, such as the workers and each platform's feed, are in `target/release-0.1.0-work`. To keep builds off a small disk, set `CARGO_TARGET_DIR`: every build goes there, and so do both release folders unless `XT_RELEASE_DIR` names another directory. `XT_TRAY_TARGET_DIR` moves the tray's build on its own. Each stage refuses to replace a file an earlier run made, so start with fresh folders. To try the install script against this build, pin the disposable key in a copy of `site/install.sh` with `scripts/release-key.py pin`, then follow step 4 above. An ad hoc Mac build installs only from a local feed.

## What isn't automated

* Notarisation, Developer ID signing and the Apple secrets are used only on GitHub's runners. They can't be tested without a real tag.
* The weekly feed refresh can't be tested without a published release.
* The Windows client isn't part of the release.
