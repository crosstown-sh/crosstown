"""Build an Apple Silicon or Intel app archive. Never install it, upload it or change PATH."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib

from credits import credits
from package import ROOT, layout, target_dirs

PROGRAMS = ("xt", "xtd", "xt-tray")
# One job by default. Release machines with more memory can raise it.
JOBS = os.environ.get("XT_BUILD_JOBS", "1")
ARCHES = {"arm64": ("arm64", "aarch64-apple-darwin"), "x64": ("x86_64", "x86_64-apple-darwin")}
WORKER_TARGETS = {"linux-arm64": "aarch64-unknown-linux-musl", "linux-x64": "x86_64-unknown-linux-musl"}


def invoke(*args):
    return subprocess.run(args, stdout=subprocess.PIPE, check=True, text=True).stdout.strip()


def worker_pins(paths, version):
    pins = {}
    for key, path in paths.items():
        if key not in ("linux-arm64", "linux-x64"):
            raise ValueError(f"unsupported app worker {key}")
        if path.is_symlink() or not path.is_file() or not 64 <= path.stat().st_size <= (128 << 20):
            raise ValueError(f"invalid worker input {path}")
        data = path.read_bytes()
        cpu, arch = (183, "aarch64") if key == "linux-arm64" else (62, "x86_64")
        marker = f"crosstown/xtd-build/v1 linux {arch} 1 {version}\n".encode()
        if (not data.startswith(b"\x7fELF\x02\x01\x01") or int.from_bytes(data[16:18], "little") not in (2, 3)
                or int.from_bytes(data[18:20], "little") != cpu or data.count(marker) != 1):
            raise ValueError(f"wrong worker platform, protocol or version for {key}")
        pins[key] = {"length": len(data), "sha256": hashlib.sha256(data).hexdigest()}
    return pins


def compile_programs(pins, arch):
    cpu, target = ARCHES[arch]
    # Keep native defaults in their established locations. Cross builds
    # always use their own target directory for all three executables.
    cross = [] if os.uname().machine == cpu else ["--target", target]
    # Only hashes and lengths are compiled in. A launch environment or
    # writable file beside the bundle cannot add or replace a trusted worker.
    env = dict(os.environ, XT_APP_WORKER_PINS=json.dumps(pins, sort_keys=True, separators=(",", ":")))
    # Name both directories, so CARGO_TARGET_DIR can't send a build somewhere layout() doesn't read.
    client, tray = target_dirs()
    subprocess.run(["cargo", "build", "--locked", "--release", "-j", JOBS, "--bins",
                    "--target-dir", client, *cross], cwd=ROOT, env=env, check=True)
    subprocess.run(["cargo", "build", "--locked", "--release", "-j", JOBS,
                    "--manifest-path", "tray/Cargo.toml", "--target-dir", tray, *cross], cwd=ROOT, check=True)
    return target if cross else None


def check_workers(app, pins):
    if not pins:
        return
    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        config = home / "targets.toml"
        entries = []
        for key in pins:
            system, arch = key.split("-", 1)
            entries.append(f"[targets.{key}]\nkind='ssh'\nhost='unused.invalid'\nwork_dir='/work'\n"
                           f"os='{system}'\narch='{arch}'\nssh=['/usr/bin/false']\n")
        config.write_text("\n".join(entries))
        env = dict(HOME=str(home), PATH="/usr/bin:/bin", XT_CONFIG=str(config), XT_STATE_DIR=str(home / "state"))
        client = app / "Contents/MacOS/xt"
        proc = subprocess.run([client, "doctor", "--ssh", "--offline", "--json"],
                              env=env, cwd=home, check=True, capture_output=True, timeout=30)
        report = json.loads(proc.stdout)
        if not report["offline"] or report["failed"] or {r["target"] for r in report["workers"]} != set(pins):
            raise ValueError("incomplete app worker coverage")
        for row in report["workers"]:
            helper = row["helper"]
            if (helper["source"] != "app bundle" or helper["evidence"] != "build_record"
                    or helper["sha256"] != pins[row["target"]]["sha256"]):
                raise ValueError(f"unexpected worker for {row['target']}")


def developer_identities():
    output = invoke("/usr/bin/security", "find-identity", "-v", "-p", "codesigning")
    for line in output.splitlines():
        entry = re.fullmatch(r'\s*\d+\)\s+([0-9A-Fa-f]{40})\s+"(Developer ID Application: .+ \(([A-Z0-9]{10})\))"\s*', line)
        if entry:
            yield entry.groups()


def developer_identity(selector):
    # Resolve an exact local identity before requesting a real timestamp.
    matches = [(fingerprint, team) for fingerprint, name, team in developer_identities()
               if selector in (team, name) or selector.upper() == fingerprint.upper()]
    if len(matches) != 1:
        raise ValueError("choose one valid Developer ID Application identity by Team ID, exact name or SHA-1 fingerprint")
    return matches[0]


def signing_check(selector=None):
    """Inspect local prerequisites without requesting a timestamp or contacting a notary."""
    for tool in ("notarytool", "stapler"):
        print(tool, invoke("/usr/bin/xcrun", "--find", tool))
    if selector is None:
        choices = list(developer_identities())
        if not choices:
            raise ValueError("No valid Developer ID Application identity with a private key. "
                             "In Xcode settings, open Apple Accounts, select your team and Manage Certificates.")
        if len(choices) > 1:
            raise ValueError("Several Developer ID Application identities found. Select one with --identity.")
        team = choices[0][2]
    else:
        _, team = developer_identity(selector)
    print("Developer ID Application identity found for team", team)
    print("Notarisation credentials are checked separately at submission.")


def check_distribution(app, team):
    if not re.fullmatch("[A-Z0-9]{10}", team):
        raise ValueError("expected an Apple Team ID")
    # Check each executable against the requested team and Developer ID
    # certificate class, independent of the user's other signing identities.
    requirement = ('anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists '
                   'and certificate leaf[field.1.2.840.113635.100.6.1.13] exists '
                   f'and certificate leaf[subject.OU] = "{team}"')
    for name in ("xt", "xtd", None):
        path = app / "Contents/MacOS" / name if name else app
        identifier = "io.crosstown." + (name or "tray")
        invoke("/usr/bin/codesign", "--verify", "--strict",
               "-R=" + requirement + f' and identifier "{identifier}"', path)
        info = subprocess.run(["/usr/bin/codesign", "-d", "--verbose=4", path],
                              capture_output=True, text=True, check=True).stderr
        if not re.search(r"^CodeDirectory .*flags=.*\bruntime\b", info, re.M) or not re.search(r"^Timestamp=.", info, re.M):
            raise ValueError(f"missing hardened runtime or secure timestamp on {identifier}")


def bundle_cpu(app):
    binaries = app / "Contents/MacOS"
    cpus = set()
    for name in PROGRAMS:
        exe = binaries / name
        if exe.is_symlink() or not exe.is_file() or not os.access(exe, os.X_OK):
            raise ValueError(f"expected executable {name}")
        cpus.add(invoke("/usr/bin/lipo", "-archs", exe))
    if len(cpus) != 1 or not cpus.issubset({cpu for cpu, _ in ARCHES.values()}):
        raise ValueError("expected a single matching Mac architecture for xt, xtd and xt-tray")
    return cpus.pop()


def check_bundle(app, pins):
    contents = app / "Contents"
    meta = plistlib.loads((contents / "Info.plist").read_bytes())
    if meta["CFBundleExecutable"] != "xt-tray" or not meta["LSUIElement"]:
        raise ValueError("expected the menu bar app")
    binaries = contents / "MacOS"
    if {p.name for p in binaries.iterdir()} != set(PROGRAMS):
        raise ValueError("unexpected bundle programs")
    bundle_cpu(app)
    for name in ("xt", "xtd"):
        if invoke(binaries / name, "--version") != name + " " + meta["CFBundleShortVersionString"]:
            raise ValueError(f"version mismatch for {name}")
    invoke("/usr/bin/codesign", "--verify", "--deep", "--strict", app)
    check_workers(app, pins)


def build(output, identity=None, workers=None, arch="arm64"):
    if sys.platform != "darwin":
        raise ValueError("build the macOS archive on a Mac")
    if output.suffix != ".zip" or os.path.lexists(output):
        raise ValueError("use a new .zip destination")
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
    if tomllib.loads((ROOT / "tray/Cargo.toml").read_text())["package"]["version"] != version:
        raise ValueError("tray and client versions differ")
    if identity is not None:
        identity, team = developer_identity(identity)
    workers = workers or {}
    pins = worker_pins(workers, version)
    # Always refresh the pair, including when dropping a previous build’s pins.
    if any(f"macOS-{label}" in output.name and label != arch for label in ARCHES):
        raise ValueError("output name must match the requested Mac architecture")
    cross = compile_programs(pins, arch)
    bundle, files, _ = layout("darwin")
    if cross:
        for name in PROGRAMS:
            dest = "Contents/MacOS/" + name
            files[dest] = files[dest].parents[1] / cross / "release" / name
    for key, path in workers.items():
        files[f"Contents/Resources/Workers/xtd-{key}"] = path
    builds = [(manifest, ARCHES[arch][1]) for manifest in ("Cargo.toml", "tray/Cargo.toml")]
    builds += [("Cargo.toml", WORKER_TARGETS[key]) for key in workers]
    files["Contents/Resources/Credits.txt"] = credits(version, builds)
    with tempfile.TemporaryDirectory(dir=output.parent) as scratch:
        stage = Path(scratch)
        app = stage / bundle
        # Finder installs by moving a single self-contained bundle. Omit
        # the developer staging receipt since signing changes executable bytes.
        for name, src in files.items():
            dest = app / name
            dest.parent.mkdir(parents=True, exist_ok=True)
            if name == "Contents/Info.plist":
                meta = plistlib.loads(src)
                meta.update(CFBundleVersion=version, CFBundleShortVersionString=version)
                dest.write_bytes(plistlib.dumps(meta))
            elif isinstance(src, bytes):
                dest.write_bytes(src)
                dest.chmod(0o644)
            else:
                if src.is_symlink() or not src.is_file():
                    raise ValueError(f"missing or linked input {src}")
                shutil.copyfile(src, dest)
                dest.chmod(0o755 if dest.parent.name == "MacOS" else 0o644)
        if bundle_cpu(app) != ARCHES[arch][0]:
            raise ValueError("compiled programs do not match the requested Mac architecture")
        sign_archive(app, output, pins, identity, team if identity else None)


def sign_archive(app, output, pins, identity, team):
    stage, bundle = app.parent, app.name
    if bool(identity) != bool(team):
        raise ValueError("Developer ID signing requires an identity and team")
    sign = ["/usr/bin/codesign", "--force", "--options", "runtime", "--sign", identity or "-",
            "--timestamp" if identity else "--timestamp=none"]
    for name in ("xt", "xtd"):
        invoke(*sign, "--identifier", "io.crosstown." + name, app / "Contents/MacOS" / name)
    invoke(*sign, app)
    check_bundle(app, pins)
    archive = stage / "app.zip"
    invoke("/usr/bin/ditto", "-c", "-k", "--norsrc", "--keepParent", app, archive)
    restored = stage / "Test Applications"
    invoke("/usr/bin/ditto", "-x", "-k", archive, restored)
    check_bundle(restored / bundle, pins)
    if identity:
        check_distribution(restored / bundle, team)
    with archive.open("rb") as f:
        checksum = hashlib.file_digest(f, "sha256").hexdigest()
    # Publish locally only after an independent extraction passes.
    os.link(archive, output)
    print(f"{checksum}  {output.name}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, nargs="?")
    parser.add_argument("--arch", choices=ARCHES, default="arm64", help="Apple Silicon (arm64) or Intel (x64)")
    parser.add_argument("--check-signing", action="store_true",
                        help="Check local Xcode tools and Developer ID without building or submitting")
    parser.add_argument("--identity", help="Developer ID Application Team ID, exact identity or fingerprint")
    parser.add_argument("--worker", metavar="PLATFORM=FILE", action="append", default=[],
                        help="Bundle a prebuilt linux-arm64 or linux-x64 xtd and rebuild the pinned Mac pair")
    args = parser.parse_args()
    workers = {}
    for value in args.worker:
        key, sep, path = value.partition("=")
        if not sep or not path or key in workers:
            parser.error("provide each worker once as PLATFORM=FILE")
        workers[key] = Path(path)
    try:
        if args.check_signing:
            if args.output or workers:
                parser.error("--check-signing takes no output or worker inputs")
            signing_check(args.identity)
        elif args.output:
            build(args.output.absolute(), args.identity, workers, args.arch)
        else:
            parser.error("supply an output ZIP or use --check-signing")
    except (ValueError, OSError, subprocess.CalledProcessError) as err:
        raise SystemExit(str(err)) from None
