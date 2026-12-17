#!/bin/sh
# Install Crosstown: xt, xtd and the tray app, from its signed GitHub release.
#
#   curl -fsSL https://crosstown.sh/install | sh
#   curl -fsSL https://crosstown.sh/install | sh -s -- --version 0.2.0
#   curl -fsSL https://crosstown.sh/install | sh -s -- --uninstall [--purge]
#
# It needs no sudo. It installs into ~/.local/share/crosstown and links
# ~/.local/bin/xt. Shell profiles, other installations and files it didn't
# make stay untouched. Read it before you run it: https://crosstown.sh/install
#
# XT_INSTALL_BASE  mirror of https://github.com/crosstown-sh/crosstown/releases
#                  with the same latest/download/ layout
# XT_INSTALL_FEED  update feed: an HTTPS directory ending in / or an absolute path
set -eu

# Crosstown's release key, in three forms of one Ed25519 key. The update feed
# and SHA256SUMS are both signed with it. scripts/release-key.py writes these.
release_key='7f4f5485b1b390fb7a0fe696ee0a63bbf9af5c7b304371edd090c331604a5a2c'
release_ssh_key='ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIH9PVIWxs5D7eg/mlu4KY7v5r1x7MENx7dCQwzFgSlos'
release_pem_key='MCowBQYDK2VwAyEAf09UhbGzkPt6D+aW7gpju/mvXHswQ3Ht0JDDMWBKWiw='

base_default='https://github.com/crosstown-sh/crosstown/releases'
principal='release@crosstown.sh'
namespace='crosstown-release'
marker_name='install-sh.txt'

say() { printf '%s\n' "$*"; }
warn() { printf 'crosstown install: %s\n' "$*" >&2; }
die() { warn "$*"; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

usage() {
    cat <<'EOF'
Install Crosstown for this account, with no sudo.

  sh install.sh                  install the latest release
  sh install.sh --version X.Y.Z  stop unless the latest release is X.Y.Z
  sh install.sh --uninstall      remove what this script installed, keep settings and history
  sh install.sh --uninstall --purge
                                 also delete Crosstown's settings, history and shims

From the web: curl -fsSL https://crosstown.sh/install | sh -s -- --uninstall
EOF
}

# --- paths -------------------------------------------------------------------

setup_paths() {
    [ -n "${HOME:-}" ] || die "HOME is not set."
    case $HOME in /?*) ;; *) die "HOME must be an absolute path." ;; esac
    [ -d "$HOME" ] || die "HOME ($HOME) is not a directory."
    data_dir="$HOME/.local/share"
    root="$data_dir/crosstown"
    bin_dir="$HOME/.local/bin"
    link="$bin_dir/xt"
    marker="$root/$marker_name"
    config_dir="${XDG_CONFIG_HOME:-$HOME/.config}/crosstown"
    state_dir="${XDG_STATE_HOME:-$HOME/.local/state}/crosstown"
    case $config_dir in /?*/crosstown) ;; *) die "XDG_CONFIG_HOME must be an absolute path." ;; esac
    case $state_dir in /?*/crosstown) ;; *) die "XDG_STATE_HOME must be an absolute path." ;; esac
    # The state directory a Crosstown command in this shell would use.
    active_state="${XT_STATE_DIR:-$state_dir}"
}

detect_platform() {
    case $(uname -s) in
        Linux) os=linux ;;
        Darwin) os=macos ;;
        *) die "Crosstown runs on Linux and macOS. This is $(uname -s)." ;;
    esac
    case $(uname -m) in
        x86_64 | amd64) arch=x64 ;;
        aarch64 | arm64) arch=arm64 ;;
        *) die "Crosstown runs on x86-64 and ARM64. This is $(uname -m)." ;;
    esac
    # A Mac with Apple silicon reports x86_64 under Rosetta. Use the native build.
    if [ "$os" = macos ] && [ "$arch" = x64 ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ]; then
        arch=arm64
    fi
    if [ "$os" = linux ]; then
        archive="Crosstown-linux-$arch.tar.gz"
        app_bin="Crosstown/bin"
    else
        archive="Crosstown-macOS-$arch.zip"
        app_bin="Crosstown.app/Contents/MacOS"
    fi
}

# --- downloads ---------------------------------------------------------------

setup_source() {
    base=${XT_INSTALL_BASE:-$base_default}
    base=${base%/}
    case $base in
        https://?*) proto='=https' ;;
        # Plain HTTP only for a mirror on this computer, as in tests.
        http://127.0.0.1:* | http://127.0.0.1/* | http://localhost:* | http://localhost/*) proto='=http' ;;
        *) die "XT_INSTALL_BASE must be an https:// URL." ;;
    esac
    downloads="$base/latest/download"
    feed=${XT_INSTALL_FEED:-$downloads/}
    case $feed in
        https://?*/) ;;
        /?*) ;;
        *) die "XT_INSTALL_FEED must be an HTTPS directory ending in / or an absolute path." ;;
    esac
}

fetch() {
    # fetch NAME DEST
    if have curl; then
        curl -fsSL --proto "$proto" --retry 2 -o "$2" "$downloads/$1" || die "Couldn't download $downloads/$1"
    elif have wget; then
        wget -q -O "$2" "$downloads/$1" || die "Couldn't download $downloads/$1"
    else
        die "Install curl or wget, then run this again."
    fi
}

sha256_of() {
    if have sha256sum; then
        sha256sum "$1" | cut -d ' ' -f 1
    elif have shasum; then
        shasum -a 256 "$1" | cut -d ' ' -f 1
    elif have openssl; then
        openssl dgst -sha256 -r "$1" | cut -d ' ' -f 1
    else
        die "Install sha256sum (coreutils) or shasum, then run this again."
    fi
}

# --- signature ---------------------------------------------------------------

openssl3() {
    have openssl || return 1
    case $(openssl version 2>/dev/null) in
        "OpenSSL "[3-9].* | "OpenSSL "[1-9][0-9].*) return 0 ;;
    esac
    return 1
}

# Check SHA256SUMS with tools the system already has. Never with the
# downloaded xt, which this list is about to vouch for.
verify_sums() {
    tried=''
    use=${XT_INSTALL_VERIFIER:-any}
    case $use in any | ssh-keygen | openssl) ;; *) die "XT_INSTALL_VERIFIER must be ssh-keygen or openssl." ;; esac
    if [ "$use" != openssl ] && have ssh-keygen; then
        printf '%s namespaces="%s" %s\n' "$principal" "$namespace" "$release_ssh_key" > "$tmp/allowed_signers"
        if ssh-keygen -Y verify -f "$tmp/allowed_signers" -I "$principal" -n "$namespace" \
            -s "$tmp/SHA256SUMS.sshsig" < "$tmp/SHA256SUMS" > "$tmp/verify.log" 2>&1; then
            return 0
        fi
        first=$(head -n 1 "$tmp/verify.log")
        case $first in
            # OpenSSH before 8.1 has no -Y. That's a missing verifier, not a bad signature.
            *option*Y*) ;;
            *) tried="ssh-keygen: $first" ;;
        esac
    fi
    if [ "$use" != ssh-keygen ] && openssl3; then
        { printf 'crosstown/sha256sums/v1\000'; cat "$tmp/SHA256SUMS"; } > "$tmp/signed"
        printf '%s\n' '-----BEGIN PUBLIC KEY-----' "$release_pem_key" '-----END PUBLIC KEY-----' > "$tmp/release.pem"
        if openssl pkeyutl -verify -pubin -inkey "$tmp/release.pem" -rawin -in "$tmp/signed" \
            -sigfile "$tmp/SHA256SUMS.sig" > "$tmp/verify.log" 2>&1; then
            return 0
        fi
        tried="${tried:+$tried; }openssl: $(head -n 1 "$tmp/verify.log")"
    fi
    if [ -z "$tried" ]; then
        die "Can't check the release signature: this system has neither ssh-keygen (OpenSSH 8.1 or later) nor OpenSSL 3. Install one of them (Debian and Ubuntu: openssh-client or openssl; Fedora: openssh-clients or openssl; Alpine: openssh-keygen or openssl) and run this again. Nothing was installed."
    fi
    die "SHA256SUMS isn't signed by Crosstown's release key ($tried). Nothing was installed."
}

download_release() {
    say "Downloading Crosstown for $os $arch from $downloads"
    for name in SHA256SUMS SHA256SUMS.sig SHA256SUMS.sshsig; do
        fetch "$name" "$tmp/$name"
    done
    verify_sums
    # Only plain 'DIGEST  NAME' lines can follow a valid signature.
    if grep -Ev '^[0-9a-f]{64}  [A-Za-z0-9][A-Za-z0-9._-]*$' "$tmp/SHA256SUMS" > /dev/null; then
        die "SHA256SUMS has an unexpected line. Nothing was installed."
    fi
    expected=$(awk -v name="$archive" '$2 == name { print $1 }' "$tmp/SHA256SUMS")
    [ -n "$expected" ] && [ "$(printf '%s\n' "$expected" | wc -l | tr -d ' ')" = 1 ] ||
        die "The release has no single entry for $archive. Nothing was installed."
    fetch "$archive" "$tmp/$archive"
    actual=$(sha256_of "$tmp/$archive")
    [ "$actual" = "$expected" ] ||
        die "$archive doesn't match the signed SHA256SUMS (expected $expected, got $actual). Nothing was installed."
    say "Verified $archive against the signed SHA256SUMS."
    mkdir "$tmp/package"
    if [ "$os" = linux ]; then
        tar -xzf "$tmp/$archive" -C "$tmp/package" || die "Couldn't extract $archive."
    elif have ditto; then
        ditto -x -k "$tmp/$archive" "$tmp/package" || die "Couldn't extract $archive."
    else
        unzip -q "$tmp/$archive" -d "$tmp/package" || die "Couldn't extract $archive."
    fi
    bootstrap="$tmp/package/$app_bin/xt"
    [ -x "$bootstrap" ] || die "$archive has no $app_bin/xt."
}

# --- install -----------------------------------------------------------------

check_existing() {
    if [ -e "$root" ] || [ -L "$root" ]; then
        if [ -d "$root" ] && [ ! -L "$root" ] && [ -f "$marker" ]; then
            say "Crosstown is already installed in $root."
            say "Update it from the tray's Updates menu, or run:"
            say "  $root/current/$app_bin/xt update check --root $root"
            say "To reinstall, run this script with --uninstall first."
            exit 0
        fi
        die "$root already exists and this script didn't make it. Left it untouched."
    fi
    if [ -e "$link" ] || [ -L "$link" ]; then
        die "$link already exists and this script didn't make it. Left it untouched. If another Crosstown made it, remove that link first (xt-tray --unlink-xt from that copy), then run this again."
    fi
}

install_release() {
    made=''
    for dir in "$HOME/.local" "$data_dir" "$bin_dir"; do
        [ -e "$dir" ] || [ -L "$dir" ] || made="${made}created=$dir
"
    done
    mkdir -p "$data_dir"
    say "Installing into $root"
    if ! "$bootstrap" update install --desktop --channel desktop --root "$root" --source "$feed" \
        --key "$release_key" > "$tmp/install.json" 2> "$tmp/install.log"; then
        cat "$tmp/install.log" >&2
        if grep -q 'expired or not yet valid' "$tmp/install.log"; then
            warn "The release's update manifest has expired or the clock is wrong. Check the date on this computer."
        fi
        cleanup_new_root
        die "xt update install failed. Nothing was installed."
    fi
    bin="$root/current/$app_bin"
    if [ ! -x "$bin/xt" ]; then
        cleanup_new_root
        die "The release wasn't activated (outcome: $(cat "$tmp/install.json")). Nothing was installed."
    fi
    installed=$("$bin/xt" --version | cut -d ' ' -f 2)
    if [ -n "$want_version" ] && [ "$installed" != "$want_version" ]; then
        cleanup_new_root
        die "The latest release is $installed, not $want_version. Nothing was installed."
    fi
    {
        say "Made by https://crosstown.sh/install. Remove with: sh install.sh --uninstall"
        say "version=$installed"
        printf '%s' "$made"
    } > "$marker"
    linked=0
    if "$bin/xt-tray" --link-xt > "$tmp/link.log" 2>&1; then
        linked=1
    else
        warn "Couldn't link $link: $(cat "$tmp/link.log")"
    fi
    say "linked=$linked" >> "$marker"
    report_installed
}

# The bootstrap made the root moments ago and nothing refers to it yet.
cleanup_new_root() {
    if [ -d "$root" ] && [ ! -L "$root" ] && [ ! -e "$marker" ]; then
        rm -rf -- "$root"
    fi
    remove_made_dirs "$made"
}

# Remove the folders this script created, deepest first, once they're empty.
remove_made_dirs() {
    for pass in children parent; do
        printf '%s\n' "$1" | sed -n 's/^created=//p' | while IFS= read -r dir; do
            case $pass:$dir in
                children:"$HOME"/.local/?* | parent:"$HOME"/.local) rmdir -- "$dir" 2> /dev/null || true ;;
            esac
        done
    done
}

on_path() {
    case ":${PATH:-}:" in *":$1:"* | *":$1/:"*) return 0 ;; esac
    return 1
}

report_installed() {
    say ""
    say "Crosstown $installed is installed in $root."
    command_name=xt
    if [ "$linked" = 1 ]; then
        say "Linked $link."
        if ! on_path "$bin_dir"; then
            command_name=$link
            say "$bin_dir isn't on your PATH. To use plain xt, add this to your shell profile:"
            say "  export PATH=\"\$HOME/.local/bin:\$PATH\""
        fi
    else
        command_name=$bin/xt
    fi
    found=$(command -v xt 2> /dev/null || true)
    if [ -n "$found" ] && [ "$found" != "$link" ] && [ "$found" != "$bin/xt" ]; then
        say "Another xt comes first on your PATH: $found"
        say "Use $link for this installation, or put $bin_dir earlier on PATH."
        command_name=$link
    fi
    say ""
    say "Next, add this computer as a target:"
    say "  $command_name ui --connections"
    if [ "$os" = macos ]; then
        say "Open the menu bar app with: open \"$root/current/Crosstown.app\""
    else
        say "On a desktop, run $bin/xt-tray for the menu."
    fi
    say "Updates come from the tray's Updates menu. To remove Crosstown:"
    say "  curl -fsSL https://crosstown.sh/install | sh -s -- --uninstall"
}

# --- uninstall ---------------------------------------------------------------

# Programs started from this installation that are still running.
running_from_root() {
    if [ -d /proc/self ]; then
        for exe in /proc/[0-9]*/exe; do
            target=$(readlink "$exe" 2> /dev/null || true)
            case $target in "$root"/*) pid=${exe#/proc/}; printf '%s %s\n' "${pid%/exe}" "${target##*/}" ;; esac
        done
    else
        ps -axo pid=,command= 2> /dev/null | while read -r pid command; do
            case $command in "$root"/*) exe=${command%% *}; printf '%s %s\n' "$pid" "${exe##*/}" ;; esac
        done
    fi
}

uninstall() {
    if [ ! -e "$root" ] && [ ! -L "$root" ]; then
        say "No Crosstown installation in $root."
    elif [ -L "$root" ] || [ ! -d "$root" ] || [ ! -f "$marker" ]; then
        die "$root wasn't made by this script. Left it untouched."
    else
        remove_installation
    fi
    if [ "$purge" = 1 ]; then
        purge_data
    else
        say "Kept your settings in $config_dir and history in $active_state. Use --uninstall --purge to delete them."
    fi
}

remove_installation() {
    bin="$root/current/$app_bin"
    [ -x "$bin/xt" ] || die "$root has no current release. Remove it by hand after checking its contents."
    # 1. The queue started from here stops through its own off-switch.
    if running_from_root | grep -q ' xtd$'; then
        say "Stopping the local queue started from this installation"
        "$bin/xt" daemon stop || die "The local queue still has clients. Let its jobs finish, then run this again."
    fi
    busy=$(running_from_root)
    if [ -n "$busy" ]; then
        printf '%s\n' "$busy" >&2
        die "Programs from $root are still running. Quit Crosstown from its menu and let jobs finish, then run this again."
    fi
    # 2. The login service, if it runs this installation's xtd.
    "$bin/xt" setup xtd --uninstall || warn "Left a login service that this installation doesn't own."
    # 3. Shims, if this installation owns them. Status fails for another owner.
    if [ -d "$active_state/shims" ]; then
        if status=$("$bin/xt" shims status --json 2> /dev/null); then
            case $status in
                *'"enabled":true'*) "$bin/xt" shims off ;;
            esac
            say "Shims in $active_state/shims are off. Remove that directory from PATH in your shell profile."
        else
            say "Left the shims in $active_state/shims: another installation owns them."
        fi
    fi
    # 4. The terminal link, only if it still points here.
    if [ -L "$link" ]; then
        "$bin/xt-tray" --unlink-xt || warn "Left $link: it belongs to another installation."
    fi
    created=$(grep '^created=' "$marker" || true)
    rm -rf -- "$root"
    say "Removed $root."
    # 5. Folders this script created, once they're empty.
    remove_made_dirs "$created"
}

purge_data() {
    for dir in "$config_dir" "$state_dir"; do
        if [ -L "$dir" ]; then
            warn "Left $dir: it's a symbolic link."
        elif [ -d "$dir" ]; then
            rm -rf -- "$dir"
            say "Deleted $dir."
        fi
    done
    if [ -n "${XT_CONFIG:-}" ] && [ "$XT_CONFIG" != "$config_dir/targets.toml" ]; then
        say "Left $XT_CONFIG from XT_CONFIG. Delete it yourself if you no longer need it."
    fi
    if [ -n "${XT_STATE_DIR:-}" ] && [ "$XT_STATE_DIR" != "$state_dir" ]; then
        say "Left $XT_STATE_DIR from XT_STATE_DIR. Delete it yourself if you no longer need it."
    fi
    say "Device keys and sign-ins stay in your keychain or secret service (services crosstown.identity.v1 and crosstown)."
}

# --- main --------------------------------------------------------------------

main() {
    mode=install
    purge=0
    want_version=''
    while [ $# -gt 0 ]; do
        case $1 in
            --uninstall) mode=uninstall ;;
            --purge) purge=1 ;;
            --version)
                [ $# -ge 2 ] || die "--version needs a version, such as --version 0.2.0"
                want_version=${2#v}
                shift
                ;;
            --version=*)
                want_version=${1#--version=}
                want_version=${want_version#v}
                ;;
            -h | --help) usage; exit 0 ;;
            *) usage >&2; die "unknown option $1" ;;
        esac
        shift
    done
    case $want_version in *[!0-9A-Za-z.+-]*) die "--version takes a version such as 0.2.0" ;; esac
    if [ "$purge" = 1 ] && [ "$mode" != uninstall ]; then die "--purge only works with --uninstall"; fi
    if [ "$(id -u)" = 0 ]; then die "Run this as your own account, not root. It needs no sudo."; fi
    umask 022
    setup_paths
    detect_platform
    if [ "$mode" = uninstall ]; then
        uninstall
        exit 0
    fi
    [ "$release_key" != UNSET ] || die "This copy of the install script has no release key. Get it from https://crosstown.sh/install."
    setup_source
    check_existing
    tmp=$(mktemp -d 2> /dev/null || mktemp -d -t crosstown)
    trap 'rm -rf -- "$tmp"' EXIT
    trap 'exit 130' INT TERM
    download_release
    install_release
}

# Nothing runs until the whole script has arrived.
main "$@"
