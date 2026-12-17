#!/usr/bin/env bash
# Produce a private portable Windows client. No signing or publishing.
set -euo pipefail
umask 077
[[ $# == 1 ]] || { echo 'usage: bash scripts/package-windows.sh OUTPUT' >&2; exit 2; }
mkdir -p "$1"
out=$(cd "$1" && pwd)
cd "$(dirname "$0")/.."
triple=x86_64-pc-windows-gnu
tools=${XT_LLVM_BIN:-/opt/homebrew/opt/llvm/bin}
sysroot=${XT_WINDOWS_SYSROOT:-$(rustc --print sysroot)}
[[ $sysroot == /* && -d $sysroot/lib/rustlib/$triple/lib && ! $sysroot =~ [[:space:]] ]] ||
    { echo "Expected a space-free absolute Rust sysroot with $triple" >&2; exit 1; }
[[ $tools == /* && ! $tools =~ [[:space:]] ]] || exit 1
for tool in llvm-rc llvm-cvtres llvm-dlltool llvm-readobj; do
    [[ -x $tools/$tool ]] || { echo "Missing $tools/$tool" >&2; exit 1; }
done
export PATH="$tools:$PATH"
host=$(rustc -vV | awk '/^host:/{print $2}')
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER="$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld"
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="--sysroot=$sysroot -Cdlltool=$tools/llvm-dlltool -Clinker-flavor=ld.lld -Clink-self-contained=yes -Clink-arg=--no-insert-timestamp"
export CARGO_PROFILE_RELEASE_STRIP=symbols
cargo build --manifest-path tray/Cargo.toml --target-dir tray/target --target "$triple" --release --locked -j 2
python3 - "$out" "tray/target/$triple/release/xt-tray.exe" <<'PY'
import hashlib, io, re, subprocess, sys, tomllib, zipfile
from pathlib import Path

output, binary = map(Path, sys.argv[1:])
version = tomllib.loads(Path('tray/Cargo.toml').read_text())['package']['version']
exe = binary.read_bytes()
info = subprocess.check_output(['llvm-readobj', '--file-headers', '--coff-resources', '--coff-imports', binary], text=True)
for field in ('Machine: IMAGE_FILE_MACHINE_AMD64', 'Subsystem: IMAGE_SUBSYSTEM_WINDOWS_GUI',
              'Type: GROUP_ICON ', 'Type: VERSIONINFO ', 'Type: MANIFEST ', 'CertificateTableSize: 0x0'):
    if field not in info:
        sys.exit('Unexpected Windows binary, missing ' + field)
if not re.search(r'Type: DIALOG [^\]]*?Name: \(ID 101\)', info) or b'level="asInvoker"' not in exe:
    sys.exit('Missing Connect dialog or incorrect privilege level')
system = set('dwmapi imm32 kernel32 ntdll ole32 user32 ws2_32 bcryptprimitives msvcrt shell32 shlwapi gdi32 comctl32 msimg32 userenv rpcrt4 combase oleaut32 uxtheme advapi32'.split())
imports = set(re.findall(r'^\s*name: (\S+)\.dll$', info.lower(), re.MULTILINE))
if 'user32' not in imports or any(not name.startswith('api-ms-win-') for name in imports - system):
    sys.exit(f'Check Windows DLL dependencies {sorted(imports - system)}')
files = {'xt-tray.exe': exe, 'README.txt': Path('tray/windows/README.txt').read_text().replace('\n','\r\n').encode()}
files['SHA256SUMS'] = ''.join(f'{hashlib.sha256(data).hexdigest()}  {name}\n' for name, data in files.items()).encode()
buf = io.BytesIO()
with zipfile.ZipFile(buf, 'w') as archive:
    for name, data in files.items():
        archive.writestr(zipfile.ZipInfo('Crosstown/' + name), data, compress_type=zipfile.ZIP_DEFLATED)
dest = output / f'Crosstown-{version}-Windows-x64-unsigned.zip'
with dest.open('xb') as stream:
    stream.write(buf.getvalue())
print(hashlib.sha256(buf.getvalue()).hexdigest(), dest)
PY
