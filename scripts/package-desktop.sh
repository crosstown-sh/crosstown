#!/usr/bin/env bash
# Build private desktop candidates from the same two immutable worker files.
# No installation, Developer ID signing, notarisation or publication.
set -euo pipefail

if [[ $# != 2 || ! "$1" =~ ^(workers|macos|linux|linux-arm64|linux-x64|verify|all)$ ]]; then
    echo "usage: bash scripts/package-desktop.sh {workers|macos|linux|linux-arm64|linux-x64|verify|all} OUTPUT" >&2
    exit 2
fi
case "$2" in
    /*) output=$2 ;;
    *) output=$PWD/$2 ;;
esac
cd "$(dirname "$0")/.."
version=$(python3 -B -c 'import tomllib; print(tomllib.load(open("Cargo.toml","rb"))["package"]["version"])')
build_dir=${XT_LINUX_TARGET_DIR:-"$PWD/target/linux-desktop"}
workers=$output/workers
unset XT_APP_WORKER_PINS
# Local Rust component archives are an alternative to rustup-installed
# targets. On a Mac the default ar/ranlib can emit empty Linux archives.
linux_environment() {
    if [[ -n ${XT_MUSL_COMPONENTS:-} ]]; then
        local rust_version tools linker arch triple std upper
        rust_version=$(rustc --version | awk '{print $2}')
        tools=${XT_LLVM_BIN:-/opt/homebrew/opt/llvm/bin}
        linker="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | awk '/^host: / {print $2}')/bin/rust-lld"
        for exe in "$tools/clang" "$tools/llvm-ar" "$tools/llvm-ranlib" "$linker"; do
            [[ -x $exe ]] || { echo "Missing tool $exe" >&2; return 1; }
        done
        for arch in aarch64 x86_64; do
            upper=$(echo "$arch" | tr '[:lower:]' '[:upper:]')
            triple=$arch-unknown-linux-musl
            std="$XT_MUSL_COMPONENTS/rust-std-$rust_version-$triple/rust-std-$triple"
            [[ $std == /* && -d "$std/lib/rustlib/$triple" && ! $std =~ [[:space:]] ]] ||
                { echo "Expected an absolute, space-free component path for $triple" >&2; return 1; }
            export "AR_${arch}_unknown_linux_musl=$tools/llvm-ar"
            export "RANLIB_${arch}_unknown_linux_musl=$tools/llvm-ranlib"
            export "CC_${arch}_unknown_linux_musl=$tools/clang"
            export "CFLAGS_${arch}_unknown_linux_musl=-ffreestanding -nostdlibinc -DRING_CORE_NOSTDLIBINC=1"
            export "CARGO_TARGET_${upper}_UNKNOWN_LINUX_MUSL_LINKER=$linker"
            export "CARGO_TARGET_${upper}_UNKNOWN_LINUX_MUSL_RUSTFLAGS=--sysroot=$std -Clinker-flavor=ld.lld -Clink-self-contained=yes"
        done
    fi
}

build_workers() (
    linux_environment
    mkdir -p "$workers"
    local arch triple name path
    for arch in aarch64 x86_64; do
        triple=$arch-unknown-linux-musl
        if [[ $arch == aarch64 ]]; then name=arm64; else name=x64; fi
        cargo build --locked --release --bin xtd --target "$triple" --target-dir "$build_dir" -j 2
        path=$workers/xtd-linux-$name
        if [[ ! -e $path && ! -L $path ]]; then
            (set -C; cat "$build_dir/$triple/release/xtd" > "$path")
        fi
        [[ -f $path && ! -L $path ]] && cmp "$build_dir/$triple/release/xtd" "$path" ||
            { echo "Worker changed. Use a fresh output directory." >&2; exit 1; }
    done
)

build_macos() (
    for arch in arm64 x64; do
        python3 -B tray/macos.py --arch "$arch" "$output/Crosstown-$version-macOS-$arch-preview.zip" \
            --worker "linux-arm64=$workers/xtd-linux-arm64" --worker "linux-x64=$workers/xtd-linux-x64"
    done
)

build_linux() (
    linux_environment
    for arch in "$@"; do
        if [[ $arch == arm64 ]]; then other=x64; else other=arm64; fi
        python3 -B tray/linux.py "$arch" --target-dir "$build_dir" \
            --worker "$workers/xtd-linux-$other" "$output/Crosstown-$version-linux-$arch-preview.tar.gz"
    done
)

verify() (
    cd "$output"
    for arch in arm64 x64; do
        mac="Crosstown-$version-macOS-$arch-preview.zip"
        linux="Crosstown-$version-linux-$arch-preview.tar.gz"
        [[ -f "$mac" && ! -L "$mac" && -f "$linux" && ! -L "$linux" ]] ||
            { echo "Expected both archives for $arch" >&2; exit 1; }
        for cpu in arm64 x64; do
            worker="xtd-linux-$cpu"
            [[ -f workers/$worker && -s workers/$worker && ! -L workers/$worker ]] ||
                { echo "Expected a regular worker file at workers/$worker" >&2; exit 1; }
            unzip -p "$mac" "Crosstown.app/Contents/Resources/Workers/$worker" | cmp - "workers/$worker" ||
                { echo "$mac does not contain the expected $worker" >&2; exit 1; }
            if [[ $arch != "$cpu" ]]; then
                tar -xOzf "$linux" "Crosstown/libexec/crosstown/$worker" | cmp - "workers/$worker" ||
                    { echo "$linux does not contain the expected $worker" >&2; exit 1; }
            fi
        done
    done
    files=("Crosstown-$version-linux-arm64-preview.tar.gz" "Crosstown-$version-linux-x64-preview.tar.gz"
           "Crosstown-$version-macOS-arm64-preview.zip" "Crosstown-$version-macOS-x64-preview.zip")
    if [[ -e SHA256SUMS || -L SHA256SUMS ]]; then
        [[ -f SHA256SUMS && ! -L SHA256SUMS ]] || exit 1
        shasum -a 256 "${files[@]}" | cmp - SHA256SUMS ||
            { echo "The archives do not match SHA256SUMS" >&2; exit 1; }
    else
        (set -C; shasum -a 256 "${files[@]}" > SHA256SUMS)
    fi
    cat SHA256SUMS
)

case "$1" in
    all) build_workers; build_macos; build_linux arm64 x64; verify ;;
    workers) build_workers ;;
    macos) build_macos ;;
    linux) build_linux arm64 x64 ;;
    linux-arm64|linux-x64) build_linux "${1#linux-}" ;;
    verify) verify ;;
esac
