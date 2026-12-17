"""Compare a candidate with the current ledger without opening live xt state for writes."""
import argparse
import collections
import fcntl
import json
import os
import platform
from pathlib import Path
import subprocess
import tempfile
import tomllib


def owners(root):
    counts = collections.Counter()
    for path in (root / "runs").glob("*/meta.json"):
        meta = json.loads(path.read_bytes())
        if meta["state"] not in ("running", "queued"):
            continue
        with (path.parent / "owner").open("rb") as handle:
            try:
                fcntl.flock(handle, fcntl.LOCK_SH | fcntl.LOCK_NB)
                counts["owner gone"] += 1
            except BlockingIOError:
                counts["owned"] += 1
    counts["queued files"] = len(list((root / "queue").iterdir()))
    print("Run locks", dict(counts))
    return counts["owned"] + counts["queued files"]


def worker_arch(arch):
    return {"aarch64": "arm64", "x86_64": "x64"}.get(arch, arch)


def helper_matches(helper, wanted):
    """Reject a wrong local binary before the SSH probe can install it."""
    if not helper.is_file():
        return False
    with helper.open("rb") as stream:
        header = stream.read(64)
    if not header:
        return False
    system, arch = wanted
    if system == "linux":
        # The supported Linux workers use little-endian ELF64. ARM64 is
        # EM_AARCH64 and x64 is EM_X86_64. PIE can be ET_DYN.
        machine = {"arm64": 183, "x64": 62}.get(arch)
        return (len(header) == 64 and header[:7] == b"\x7fELF\x02\x01\x01"
                and int.from_bytes(header[16:18], "little") in (2, 3)
                and int.from_bytes(header[18:20], "little") == machine)
    if system == "macos":
        # Let file inspect both thin and universal Mach-O binaries.
        info = subprocess.run(["/usr/bin/file", "-bL", str(helper.resolve())],
                              capture_output=True, text=True, env={"LC_ALL": "C"})
        cpu = {"arm64": "arm64", "x64": "x86_64"}.get(arch)
        return (info.returncode == 0 and "Mach-O" in info.stdout and "executable" in info.stdout
                and cpu is not None and cpu in info.stdout)
    return False


def check_workers(binary, cfg, config=None):
    # A managed installation can ship extra SSH workers. Use its authenticated
    # generation and the same offline selection logic as the client. Standalone
    # pilot binaries predate this command and keep the local header check below.
    managed = binary.parent.parent.name == "releases" and (binary.parent / "release.json").is_file()
    app = binary.parts[-3:] == ("Contents", "MacOS", "xt") and (binary.parent.parent / "Resources/Workers").is_dir()
    portable = binary.parts[-2:] == ("bin", "xt") and (binary.parent.parent / "libexec/crosstown").is_dir()
    if config and (managed or app or portable):
        proc = subprocess.run([binary, "doctor", "--ssh", "--offline", "--json"],
                              env={**os.environ, "XT_CONFIG": str(config)}, capture_output=True,
                              timeout=60)
        if proc.returncode not in (0, 1) or not proc.stdout:
            raise SystemExit("Managed SSH helper preflight failed. Check the installation and config.")
        result = json.loads(proc.stdout)
        expected = {name for name, target in cfg["targets"].items() if target.get("kind") == "ssh"}
        if (result["version"] != 1 or result["offline"] is not True
                or {row["target"] for row in result["workers"]} != expected):
            raise SystemExit("Unexpected managed SSH helper coverage")
        missing = []
        for row in result["workers"]:
            name = row["target"]
            if "helper" not in row:
                missing.append(name)
                print(f"{name}: {row['error']}")
            else:
                helper = row["helper"]
                print(f"{name}: {helper['source']} {helper['sha256']}. Verify with xt targets --probe {name}")
        if len(missing) != result["failed"] or bool(missing) != bool(proc.returncode):
            raise SystemExit("Inconsistent managed SSH helper report")
        return missing

    # Do not contact or install anything on a worker during accounting checks.
    host = (platform.system().lower(), platform.machine().lower())
    local = ({"darwin": "macos"}.get(host[0], host[0]), worker_arch(host[1]))
    missing = []
    for name, target in cfg["targets"].items():
        if target.get("kind") != "ssh":
            continue
        wanted = (target.get("os"), worker_arch(target.get("arch")))
        path = target.get("xtd_path")
        helper = Path(path).expanduser() if path else binary.with_name("xtd")
        if (not path and wanted != local) or not helper_matches(helper, wanted):
            missing.append(name)
            print(f"{name}: supply a native xtd_path for {wanted} before dispatch")
        else:
            print(f"{name}: local helper preflight passed. Verify with xt targets --probe {name} before dispatch")
    return missing


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("config", type=Path)
    parser.add_argument("state", type=Path)
    parser.add_argument("allowance", type=Path, help="TOML fragment with one target's oracle_allowance")
    parser.add_argument("--refresh", action="store_true", help="use the configured account for an Oracle Usage API read")
    parser.add_argument("--require-idle", action="store_true", help="fail if a run owns a lock or the queue has entries")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    root = args.state.resolve(strict=True)
    original = args.config.read_text()
    fragment = args.allowance.read_text()
    cfg = tomllib.loads(original)
    change = tomllib.loads(fragment)
    if list(change) != ["targets"] or len(change["targets"]) != 1:
        raise SystemExit("Expected one target")
    name, extra = next(iter(change["targets"].items()))
    target = cfg["targets"][name]
    if list(extra) != ["oracle_allowance"] or target["kind"] != "oracle" or target.get("api_url"):
        raise SystemExit("Expected one allowance for a standard Oracle target")
    text = original
    if "oracle_allowance" not in target:
        text += "\n" + fragment + "\n"
    if tomllib.loads(text)["targets"][name]["oracle_allowance"] != extra["oracle_allowance"]:
        raise SystemExit("Conflicting allowance")
    missing = check_workers(binary, cfg, args.config)
    if missing and args.require_idle:
        raise SystemExit("SSH helper preflight failed for " + ", ".join(missing))
    live = owners(root)
    if live and args.require_idle:
        raise SystemExit("Wait for the active client owners and queue to drain")
    with tempfile.TemporaryDirectory(prefix="xt-oracle-") as tmp:
        config = Path(tmp) / "targets.toml"
        config.write_text(text)
        state = Path(tmp) / "state"
        for pattern in ["ledger/*.jsonl", "machines/*.json", "runs/*/meta.json"]:
            for path in root.glob(pattern):
                dest = state / path.relative_to(root)
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_bytes(path.read_bytes())
                if path.name == "meta.json":
                    (dest.parent / "owner").touch()
        before = {p: p.read_bytes() for p in (state / "ledger").glob("*.jsonl")}
        env = {**os.environ, "XT_CONFIG": str(config), "XT_STATE_DIR": str(state)}
        env.pop("XT_KEY", None)

        def run(*cmd, allowed=(0,)):
            r = subprocess.run([binary, *cmd], cwd=tmp, env=env, capture_output=True, timeout=50)
            if r.returncode not in allowed:
                raise SystemExit(f"Candidate {cmd[0]} failed with exit {r.returncode}")
            return r.stdout

        rows = json.loads(run("targets", "--json"))["targets"]
        if {row["name"] for row in rows} != set(cfg["targets"]):
            raise SystemExit("Target list changed")
        print("Candidate loaded", len(rows), "targets and", len(run("ps", "--all").splitlines()) - 1, "run records")
        if args.refresh:
            # Only left reads the usage API. Plain usage could manage an
            # instance, and must never be used against a copied session.
            for path in (state / "machines").glob("usage-*.json"):
                path.unlink()
            run("left", name, "--timeout", "2h", allowed=(0, 1, 2))
        report = json.loads(run("usage", "--json"))
        members = sorted(k for k, v in cfg["targets"].items()
                         if v.get("kind") == "oracle" and v["tenancy"] == target["tenancy"])
        row = report["oracle"][members[0]]
        if row["budget"] != target["budget"] or row["currency"] != target.get("currency", ""):
            raise SystemExit("Budget terms changed")
        if before != {p: p.read_bytes() for p in (state / "ledger").glob("*.jsonl")}:
            raise SystemExit("Ledger changed in the copy")
        print(json.dumps(row, indent=2))
        if args.refresh and row["source"] != "usage_api":
            raise SystemExit("No complete signed usage reading. List-price fallback remains active.")
    if args.require_idle and owners(root):
        raise SystemExit("Work resumed during the check. Do not switch.")


if __name__ == "__main__":
    main()
