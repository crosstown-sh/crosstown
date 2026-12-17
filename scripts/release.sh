#!/usr/bin/env bash
# Build Crosstown's release assets with fixed, flat names in target/release-VERSION/
# (or RELEASE_DIR/release-VERSION/, below).
# Nothing is uploaded, tagged or installed. See docs/releasing.md.
#
#   bash scripts/release.sh VERSION                  all stages, on an Apple Silicon Mac
#   bash scripts/release.sh worker VERSION ARCH      static Linux xtd for arm64 or x64
#   bash scripts/release.sh macos VERSION ARCH       Crosstown-macOS-ARCH.zip
#   bash scripts/release.sh linux VERSION ARCH       Crosstown-linux-ARCH.tar.gz
#   bash scripts/release.sh feed VERSION PLATFORM    sign the update manifest for macos-arm64,
#                                                    macos-x64, linux-arm64 or linux-x64
#   bash scripts/release.sh assemble VERSION         merge the feeds, write and sign SHA256SUMS
#
# Environment:
#   XT_RELEASE_SEED_FILE    32-byte Ed25519 release seed (feed, assemble). Keep it outside the checkout.
#   XT_RELEASE_SEQUENCE     update sequence, default the UTC time as YYYYMMDDHHMM
#   XT_RELEASE_PARTIAL=1    assemble whatever packages exist instead of all four (local trials)
#   XT_RELEASE_ALLOW_DIRTY=1  allow uncommitted changes (local trials only)
#   XT_MACOS_TEAM           Developer ID Team ID. Unset means an ad hoc signature and no notarisation.
#   APPLE_NOTARY_KEY_FILE, APPLE_NOTARY_KEY_ID, APPLE_NOTARY_ISSUER_ID
#                           App Store Connect API key for notarytool, required with XT_MACOS_TEAM
#   XT_MUSL_COMPONENTS, XT_LLVM_BIN  cross-build Linux programs on a Mac (docs/tray.md)
#   CARGO_TARGET_DIR        Cargo's directory for every build, default target. The Mac client
#                           goes in its standalone-check folder, Linux programs in linux-desktop
#                           and the tray in tray, unless XT_TRAY_TARGET_DIR names another.
#   XT_LINUX_TARGET_DIR     Cargo target directory for Linux builds
#   XT_RELEASE_DIR          where release-VERSION and release-VERSION-work go, default CARGO_TARGET_DIR
#   XT_RELEASE_LINUX_IMAGE  image that runs Linux publish steps on a Mac, default alpine:3
#   XT_BUILD_JOBS           parallel Cargo jobs for the packagers, default 1
set -euo pipefail
umask 022

die() { echo "release: $*" >&2; exit 1; }
usage() { awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0" >&2; exit 2; }

stage=all
case ${1:-} in
    worker|macos|linux|feed|assemble) stage=$1; shift ;;
    ''|-h|--help) usage ;;
esac
[[ $# -ge 1 ]] || usage
version=$1
shift

cd "$(dirname "$0")/.."
root=$PWD
cargo_version=$(python3 -B -c 'import tomllib; print(tomllib.load(open("Cargo.toml","rb"))["package"]["version"])')
tray_version=$(python3 -B -c 'import tomllib; print(tomllib.load(open("tray/Cargo.toml","rb"))["package"]["version"])')
[[ $version == "$cargo_version" && $version == "$tray_version" ]] ||
    die "version $version differs from Cargo.toml ($cargo_version) or tray/Cargo.toml ($tray_version)"
if [[ ${XT_RELEASE_ALLOW_DIRTY:-} != 1 && -n $(git status --porcelain) ]]; then
    die "the checkout has uncommitted changes. Build releases from a clean checkout."
fi

# Relative directories are relative to the checkout.
absolute() { if [[ $1 == /* ]]; then echo "$1"; else echo "$root/$1"; fi; }
cargo_target=$(absolute "${CARGO_TARGET_DIR:-target}")
if [[ -n ${CARGO_TARGET_DIR:-} ]]; then export CARGO_TARGET_DIR=$cargo_target; fi
if [[ -n ${XT_TRAY_TARGET_DIR:-} ]]; then XT_TRAY_TARGET_DIR=$(absolute "$XT_TRAY_TARGET_DIR"); export XT_TRAY_TARGET_DIR; fi
release_dir=$(absolute "${XT_RELEASE_DIR:-$cargo_target}")
out=$release_dir/release-$version
work=$release_dir/release-$version-work
linux_target=$(absolute "${XT_LINUX_TARGET_DIR:-$cargo_target/linux-desktop}")
image=${XT_RELEASE_LINUX_IMAGE:-alpine:3}
export XT_BUILD_JOBS=${XT_BUILD_JOBS:-1}
mkdir -p "$out" "$work"

host_platform() {
    local os arch
    case $(uname -s) in Darwin) os=macos ;; Linux) os=linux ;; *) die "unsupported build host" ;; esac
    case $(uname -m) in arm64|aarch64) arch=arm64 ;; x86_64|amd64) arch=x64 ;; *) die "unsupported build CPU" ;; esac
    echo "$os-$arch"
}
host=$(host_platform)

check_arch() {
    [[ ${1:-} == arm64 || ${1:-} == x64 ]] || die "expected arm64 or x64"
}
triple() {
    if [[ $1 == arm64 ]]; then echo aarch64-unknown-linux-musl; else echo x86_64-unknown-linux-musl; fi
}
other() {
    if [[ $1 == arm64 ]]; then echo x64; else echo arm64; fi
}
mac_zip() { echo "Crosstown-macOS-$1.zip"; }
linux_tar() { echo "Crosstown-linux-$1.tar.gz"; }

# Exclusive placement. A stage never replaces an asset an earlier run made.
place() {
    local src=$1 dest=$2
    if [[ -e $dest || -L $dest ]]; then
        cmp -s "$src" "$dest" || die "$dest already exists with different contents. Use a fresh release directory."
    else
        (set -C; cat "$src" > "$dest")
    fi
}

seed_file() {
    local seed=${XT_RELEASE_SEED_FILE:-}
    [[ -n $seed && -f $seed && ! -L $seed ]] || die "set XT_RELEASE_SEED_FILE to the 32-byte release seed"
    [[ $(wc -c < "$seed" | tr -d ' ') == 32 ]] || die "the release seed must be exactly 32 bytes"
    case $seed in "$root"/*) die "keep the release seed outside the checkout" ;; esac
    echo "$seed"
}

# Linux builds on a Mac use Rust's own linker and LLVM tools, as in package-desktop.sh.
# On Linux, the matching musl-gcc builds C dependencies for the native target.
linux_environment() {
    local arch upper triple std tools linker rust_version
    if [[ -n ${XT_MUSL_COMPONENTS:-} ]]; then
        rust_version=$(rustc --version | awk '{print $2}')
        tools=${XT_LLVM_BIN:-/opt/homebrew/opt/llvm/bin}
        linker="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | awk '/^host: / {print $2}')/bin/rust-lld"
        for exe in "$tools/clang" "$tools/llvm-ar" "$tools/llvm-ranlib" "$linker"; do
            [[ -x $exe ]] || die "missing tool $exe"
        done
        for arch in aarch64 x86_64; do
            upper=$(echo "$arch" | tr '[:lower:]' '[:upper:]')
            triple=$arch-unknown-linux-musl
            std="$XT_MUSL_COMPONENTS/rust-std-$rust_version-$triple/rust-std-$triple"
            [[ $std == /* && -d "$std/lib/rustlib/$triple" && ! $std =~ [[:space:]] ]] ||
                die "expected an absolute, space-free component path for $triple"
            export "AR_${arch}_unknown_linux_musl=$tools/llvm-ar"
            export "RANLIB_${arch}_unknown_linux_musl=$tools/llvm-ranlib"
            export "CC_${arch}_unknown_linux_musl=$tools/clang"
            export "CFLAGS_${arch}_unknown_linux_musl=-ffreestanding -nostdlibinc -DRING_CORE_NOSTDLIBINC=1"
            export "CARGO_TARGET_${upper}_UNKNOWN_LINUX_MUSL_LINKER=$linker"
            export "CARGO_TARGET_${upper}_UNKNOWN_LINUX_MUSL_RUSTFLAGS=--sysroot=$std -Clinker-flavor=ld.lld -Clink-self-contained=yes"
        done
    elif [[ $host == linux-* ]]; then
        arch=$(triple "${host#linux-}")
        arch=${arch%%-*}
        if command -v musl-gcc >/dev/null && ! env | grep -q "^CC_${arch}_unknown_linux_musl="; then
            export "CC_${arch}_unknown_linux_musl=musl-gcc"
        fi
    elif [[ $host == macos-* ]]; then
        die "set XT_MUSL_COMPONENTS to build Linux programs on a Mac (see docs/tray.md)"
    fi
}

build_worker() (
    local arch=$1 target dest
    check_arch "$arch"
    target=$(triple "$arch")
    linux_environment
    # Workers carry no app pins. Both packagers pin these exact bytes.
    unset XT_APP_WORKER_PINS
    cargo build --locked --release --bin xtd --target "$target" --target-dir "$linux_target" -j "$XT_BUILD_JOBS"
    mkdir -p "$work/workers"
    dest=$work/workers/xtd-linux-$arch
    place "$linux_target/$target/release/xtd" "$dest"
    echo "worker $(shasum -a 256 "$dest" | cut -d ' ' -f 1)  xtd-linux-$arch"
)

workers_ready() {
    local arch
    for arch in "$@"; do
        [[ -f $work/workers/xtd-linux-$arch && ! -L $work/workers/xtd-linux-$arch ]] ||
            die "missing $work/workers/xtd-linux-$arch. Run the worker stage for $arch first."
    done
}

notarise() {
    local candidate=$1 result id status
    for name in APPLE_NOTARY_KEY_FILE APPLE_NOTARY_KEY_ID APPLE_NOTARY_ISSUER_ID; do
        [[ -n ${!name:-} ]] || die "set $name to notarise a Developer ID build"
    done
    [[ -f $APPLE_NOTARY_KEY_FILE ]] || die "APPLE_NOTARY_KEY_FILE is not a file"
    result=$(xcrun notarytool submit "$candidate" --key "$APPLE_NOTARY_KEY_FILE" --key-id "$APPLE_NOTARY_KEY_ID" \
        --issuer "$APPLE_NOTARY_ISSUER_ID" --wait --timeout 30m --output-format json --no-progress)
    id=$(python3 -B -c 'import json,sys; print(json.load(sys.stdin)["id"])' <<< "$result")
    status=$(python3 -B -c 'import json,sys; print(json.load(sys.stdin).get("status",""))' <<< "$result")
    echo "notarisation $id: $status"
    if [[ $status != Accepted ]]; then
        xcrun notarytool log "$id" --key "$APPLE_NOTARY_KEY_FILE" --key-id "$APPLE_NOTARY_KEY_ID" \
            --issuer "$APPLE_NOTARY_ISSUER_ID" || true
        die "Apple did not accept submission $id"
    fi
}

build_macos() {
    local arch=$1 dest candidate
    check_arch "$arch"
    [[ $host == macos-* ]] || die "build the Mac app on a Mac"
    workers_ready arm64 x64
    dest=$out/$(mac_zip "$arch")
    [[ ! -e $dest ]] || die "$dest already exists. Use a fresh release directory."
    local workers=(--worker "linux-arm64=$work/workers/xtd-linux-arm64" --worker "linux-x64=$work/workers/xtd-linux-x64")
    if [[ -z ${XT_MACOS_TEAM:-} ]]; then
        # Ad hoc signature: never touches the Keychain and never contacts Apple.
        python3 -B tray/macos.py --arch "$arch" "$dest" "${workers[@]}"
        return
    fi
    mkdir -p "$work/mac-$arch"
    candidate=$work/mac-$arch/candidate.zip
    [[ ! -e $candidate ]] || die "$candidate already exists. Use a fresh release directory."
    python3 -B tray/macos.py --arch "$arch" "$candidate" --identity "$XT_MACOS_TEAM" "${workers[@]}"
    python3 -B tray/notarize.py "$candidate" --team "$XT_MACOS_TEAM"
    notarise "$candidate"
    python3 -B tray/notarize.py "$candidate" --team "$XT_MACOS_TEAM" --staple "$dest"
}

build_linux() (
    local arch=$1 other_arch dest
    check_arch "$arch"
    other_arch=$(other "$arch")
    workers_ready "$other_arch"
    dest=$out/$(linux_tar "$arch")
    [[ ! -e $dest ]] || die "$dest already exists. Use a fresh release directory."
    linux_environment
    python3 -B tray/linux.py "$arch" --target-dir "$linux_target" --worker "$work/workers/xtd-linux-$other_arch" "$dest"
)

# Run a published program on its own platform: natively, under Rosetta for
# an Intel Mac build, or in a network-less Linux container on a Mac.
run_on() {
    local platform=$1
    shift
    if [[ $platform == "$host" || ($platform == macos-x64 && $host == macos-arm64) ]]; then
        "$@"
    elif [[ $platform == linux-* && $host == macos-* ]] && command -v docker >/dev/null; then
        local cpu=arm64
        [[ $platform == linux-x64 ]] && cpu=amd64
        docker run --rm -i --network none --platform "linux/$cpu" --user "$(id -u):$(id -g)" \
            -e HOME=/tmp -v "$work:$work" -w /tmp "$image" "$@"
    else
        die "cannot run $platform programs on $host"
    fi
}

publish_feed() {
    local platform=$1 seed sequence app from xt feed package
    seed=$(seed_file)
    sequence=${XT_RELEASE_SEQUENCE:-$(date -u +%Y%m%d%H%M)}
    [[ $sequence =~ ^[1-9][0-9]*$ ]] || die "XT_RELEASE_SEQUENCE must be a positive integer"
    app=$work/app-$platform
    feed=$work/feed-$platform
    [[ ! -e $app && ! -e $feed ]] || die "$app or $feed already exists. Use a fresh release directory."
    mkdir -p "$app" "$feed"
    case $platform in
        macos-arm64|macos-x64)
            package=$out/$(mac_zip "${platform#macos-}")
            [[ -f $package ]] || die "missing $package"
            ditto -x -k "$package" "$app"
            from=$app/Crosstown.app
            xt=$from/Contents/MacOS/xt
            ;;
        linux-arm64|linux-x64)
            package=$out/$(linux_tar "${platform#linux-}")
            [[ -f $package ]] || die "missing $package"
            tar -xzf "$package" -C "$app"
            from=$app/Crosstown
            xt=$from/bin/xt
            ;;
        *) die "expected macos-arm64, macos-x64, linux-arm64 or linux-x64" ;;
    esac
    # The package's own client checks and signs the extracted tree, then runs
    # the sealed copies before it writes the manifest.
    run_on "$platform" "$xt" update publish --desktop --from "$from" --into "$feed" --channel desktop \
        --release "$version" --sequence "$sequence" < "$seed"
}

assemble() {
    local seed packages=() missing=() arch name feed file key pinned
    seed=$(seed_file)
    for arch in arm64 x64; do
        for name in "$(mac_zip "$arch")" "$(linux_tar "$arch")"; do
            if [[ -f $out/$name ]]; then packages+=("$name"); else missing+=("$name"); fi
        done
    done
    if [[ ${#missing[@]} -gt 0 && ${XT_RELEASE_PARTIAL:-} != 1 ]]; then
        die "missing ${missing[*]}"
    fi
    [[ ${#packages[@]} -gt 0 ]] || die "no packages in $out"
    [[ ! -e $out/SHA256SUMS ]] || die "$out/SHA256SUMS already exists. Use a fresh release directory."
    # Objects are named by their SHA-256, so two feeds can share one.
    for feed in "$work"/feed-*; do
        [[ -d $feed ]] || continue
        for file in "$feed"/*; do
            name=${file##*/}
            [[ $name =~ ^desktop-(macos|linux)-(aarch64|x86_64)\.json$ || $name =~ ^[0-9a-f]{64}$ ]] ||
                die "unexpected feed file $file"
            place "$file" "$out/$name"
        done
    done
    python3 -B - "$out" <<'PY'
import hashlib, json, re, sys
from pathlib import Path
out = Path(sys.argv[1])
manifests = sorted(out.glob("desktop-*.json"))
for manifest in manifests:
    release = json.loads(manifest.read_text())["release"]
    objects = [release["xt"], release["xtd"], *release.get("workers", {}).values(),
               *release.get("desktop", {}).get("files", {}).values()]
    for item in objects:
        path = out / item["sha256"]
        if not path.is_file() or path.stat().st_size != item["length"] or \
                hashlib.sha256(path.read_bytes()).hexdigest() != item["sha256"]:
            sys.exit(f"{manifest.name} refers to a missing or damaged object {item['sha256']}")
    print(f"{manifest.name}: {release['version']} sequence {release['sequence']}, {len(objects)} objects")
referenced = {item["sha256"] for m in manifests for r in [json.loads(m.read_text())["release"]]
              for item in [r["xt"], r["xtd"], *r.get("workers", {}).values(), *r.get("desktop", {}).get("files", {}).values()]}
unused = {p.name for p in out.iterdir() if re.fullmatch("[0-9a-f]{64}", p.name)} - referenced
if unused:
    sys.exit("objects no manifest uses: " + ", ".join(sorted(unused)))
PY
    (cd "$out" && set -C && shasum -a 256 "${packages[@]}" > SHA256SUMS)
    key=$(python3 -B scripts/release-key.py sign "$seed" "$out")
    python3 -B scripts/release-key.py verify "$key" "$out"
    pinned=$(python3 -B scripts/release-key.py pinned site/install.sh)
    if [[ $pinned == UNSET ]]; then
        echo "release: site/install.sh has no release key yet. Pin $key before publishing (docs/releasing.md)." >&2
    elif [[ $pinned != "$key" ]]; then
        die "site/install.sh pins $pinned, but the release seed's key is $key"
    fi
    echo "release key $key"
    cat "$out/SHA256SUMS"
}

case $stage in
    worker) build_worker "${1:-}" ;;
    macos) build_macos "${1:-}" ;;
    linux) build_linux "${1:-}" ;;
    feed) publish_feed "${1:-}" ;;
    assemble) assemble ;;
    all)
        [[ $host == macos-arm64 ]] || die "build every stage on an Apple Silicon Mac, or use the release workflow"
        seed_file > /dev/null
        build_worker arm64
        build_worker x64
        build_macos arm64
        build_macos x64
        build_linux arm64
        build_linux x64
        for platform in macos-arm64 macos-x64 linux-arm64 linux-x64; do publish_feed "$platform"; done
        assemble
        ;;
esac
ls -l "$out"
