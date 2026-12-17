"""Build a portable Linux desktop preview with a pinned worker for the other Linux architecture."""
import argparse
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import struct
import subprocess
import tarfile
import tempfile
import tomllib

from credits import credits
from macos import JOBS, PROGRAMS, WORKER_TARGETS, worker_pins
from package import ROOT

PLATFORMS = {"arm64": ("aarch64", 183), "x64": ("x86_64", 62)}


def check_static(data, arch):
    if len(data) < 64 or data[:7] != b"\x7fELF\x02\x01\x01":
        raise ValueError("expected a Linux ELF64 executable")
    kind, machine = struct.unpack_from("<HH", data, 16)
    offset, = struct.unpack_from("<Q", data, 32)
    size, count = struct.unpack_from("<HH", data, 54)
    if (kind not in (2, 3) or machine != PLATFORMS[arch][1] or offset < 64 or size != 56
            or not count or offset + count * size > len(data)):
        raise ValueError(f"wrong Linux {arch} executable or invalid program headers")
    kinds = {struct.unpack_from("<I", data, offset + i * size)[0] for i in range(count)}
    if 1 not in kinds or 3 in kinds:
        raise ValueError("expected a self-contained executable without a system interpreter")


def pack(files, output):
    # Stable order, modes and timestamps. Omit all build-host paths and ownership.
    sums = "".join(f"{hashlib.sha256(files[name]).hexdigest()}  {name}\n" for name in sorted(files))
    entries = {**files, "SHA256SUMS": sums.encode()}
    with tempfile.TemporaryDirectory(dir=output.parent) as tmp:
        temp = Path(tmp) / "app.tar.gz"
        with temp.open("xb") as raw, gzip.GzipFile(filename="", fileobj=raw, mode="wb", mtime=0) as gz:
            with tarfile.open(fileobj=gz, mode="w|") as tar:
                for name, data in sorted(entries.items()):
                    info = tarfile.TarInfo("Crosstown/" + name)
                    info.mode = 0o755 if name.startswith("bin/") else 0o644
                    info.size = len(data)
                    tar.addfile(info, io.BytesIO(data))
        with tarfile.open(temp, mode="r:gz") as tar:
            if tar.getnames() != ["Crosstown/" + name for name in sorted(entries)]:
                raise ValueError("unexpected file layout")
            for name, data in entries.items():
                if tar.extractfile("Crosstown/" + name).read() != data:
                    raise ValueError("archive verification failed")
        with temp.open("rb") as f:
            digest = hashlib.file_digest(f, "sha256").hexdigest()
        os.link(temp, output)
    print(f"{digest}  {output.name}")


def build(arch, worker, target_dir, output):
    other, = set(PLATFORMS) - {arch}
    key = "linux-" + other
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
    if tomllib.loads((ROOT / "tray/Cargo.toml").read_text())["package"]["version"] != version:
        raise ValueError("tray and client versions differ")
    if os.path.lexists(output) or not output.name.endswith(".tar.gz"):
        raise ValueError("use a new .tar.gz destination")
    pins = worker_pins({key: worker}, version)
    data = worker.read_bytes()
    check_static(data, other)
    if hashlib.sha256(data).hexdigest() != pins[key]["sha256"]:
        raise ValueError("worker changed during packaging")
    target = PLATFORMS[arch][0] + "-unknown-linux-musl"
    env = dict(os.environ, XT_APP_WORKER_PINS=json.dumps(pins, sort_keys=True, separators=(",", ":")))
    for manifest in ("Cargo.toml", "tray/Cargo.toml"):
        subprocess.run(["cargo", "build", "--locked", "--release", "--bins", "-j", JOBS,
                        "--manifest-path", manifest, "--target", target, "--target-dir", target_dir],
                       cwd=ROOT, env=env, check=True)
    folder = target_dir / target / "release"
    worker_pins({"linux-" + arch: folder / "xtd"}, version)
    files = {"libexec/crosstown/xtd-" + key: data}
    for name in PROGRAMS:
        binary = folder / name
        if binary.is_symlink() or not binary.is_file():
            raise ValueError(f"missing or linked {name}")
        program = binary.read_bytes()
        check_static(program, arch)
        if name in ("xt", "xtd") and env["XT_APP_WORKER_PINS"].encode() not in program:
            raise ValueError(f"{name} is missing the expected worker pin")
        files["bin/" + name] = program
    files["Credits.txt"] = credits(version, [("Cargo.toml", target), ("tray/Cargo.toml", target),
                                             ("Cargo.toml", WORKER_TARGETS[key])])
    files["README.txt"] = (f"Crosstown {version} for Linux {arch}\n\n"
        "Check this archive against the release's signed SHA256SUMS before extracting it.\n"
        "The install script at https://crosstown.sh/install does this for you.\n"
        "Then check the files. From inside this directory run\n"
        "sha256sum -c SHA256SUMS\n\n"
        "Keep the directory together. In a new terminal, from this directory run\n"
        'export PATH="$PWD/bin:$PATH"\n'
        "xt --version\n\n"
        "For a persistent command, keep this directory in its permanent location and use\n"
        "xt-tray --link-xt to create ~/.local/bin/xt. Include ~/.local/bin on your PATH.\n"
        "Check with command -v xt in a new shell. Remove the link with xt-tray --unlink-xt\n"
        "before moving this folder. Existing commands and shell profiles stay untouched.\n\n"
        "For a fresh workspace with no targets, run\n"
        "xt connect local --name here --set slots=2 --set placement=automatic\n"
        "xt targets\n"
        "xt run -t here --no-source -- 'echo hello'\n"
        "xt logs --recent 1 --search hello\n\n"
        "Local commands require Bash. Install Git for project builds. Run xt-tray on a desktop\n"
        "and choose Connections to add a target. Use xt ui for the local dashboard. Keep\n"
        "the URL private. Run xt doctor --ssh --offline to check configured Linux workers.\n"
        "Extraction leaves services and shell profiles alone. To remove this build,\n"
        "finish jobs, remove any enabled login service\n"
        "or shims first, quit the app, then remove only this directory. Keep your state.\n\n"
        "Credits.txt holds Crosstown's licence and the licences of the fonts and Rust code\n"
        "in this archive.\n").encode()
    pack(files, output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("arch", choices=PLATFORMS)
    parser.add_argument("--worker", type=Path, required=True, help="prebuilt static xtd for the other Linux architecture")
    parser.add_argument("--target-dir", type=Path, default=ROOT / "target")
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    try:
        build(args.arch, args.worker, args.target_dir.absolute(), args.output.absolute())
    except (ValueError, OSError, subprocess.CalledProcessError) as err:
        raise SystemExit(str(err)) from None
