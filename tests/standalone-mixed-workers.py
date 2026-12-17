"""Publish and inspect real cross-built workers. This never opens an SSH connection."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import runpy
import subprocess
import tomllib
import tempfile


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True, help="native xt and xtd directory")
    parser.add_argument("--worker", action="append", required=True, metavar="OS-ARCH=PATH")
    parser.add_argument("--config", type=Path, help="also check this configuration offline")
    args = parser.parse_args()
    if not __debug__:
        raise SystemExit("Run without -O to enable verification")
    native = args.bin.resolve(strict=True)
    workers = {}
    for value in args.worker:
        name, path = value.split("=", 1)
        assert name not in workers
        workers[name] = Path(path).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="xt-mixed-") as tmp:
        root = Path(tmp).resolve()
        feed, install, config = root / "feed", root / "tools", root / "targets.toml"
        feed.mkdir(mode=0o700)
        seed = os.urandom(32)
        env = dict(HOME=str(root), PATH="/usr/bin:/bin", XT_STATE_DIR=str(root / "state"),
                   XT_CONFIG=str(config))

        def run(*cmd, sign=False, cfg=config):
            result = subprocess.run(cmd, cwd=root, env={**env, "XT_CONFIG": str(cfg)},
                                    capture_output=True, input=seed if sign else b"", timeout=120)
            if result.returncode != 0:
                raise RuntimeError(result.stderr.decode() or result.stdout.decode())
            return result.stdout.decode().strip()

        xt = native / "xt"
        key = run(xt, "update", "public-key", sign=True)
        version = run(xt, "--version").split()[1]
        assert run(native / "xtd", "--build-info").endswith(" " + version)
        files = [item for path in workers.values() for item in ("--worker", path)]
        run(xt, "update", "publish", "--from", native, "--into", feed, "--sequence", "1",
            "--release", version, *files, sign=True)
        report = json.loads(run(xt, "update", "install", "--root", install,
                                "--source", feed, "--key", key))
        assert report["outcome"] == "activated"
        current = install / "current"
        assert set(report["active"]["workers"]) == set(workers)
        checksums = {}
        entries = []
        for name, path in workers.items():
            system, arch = name.split("-", 1)
            expected = digest(path)
            assert report["active"]["workers"][name]["sha256"] == expected
            assert digest(current / f"xtd-{name}") == expected
            checksums[name] = expected
            entries.append(f"[targets.{name}]\nkind='ssh'\nhost='test.invalid'\n"
                           f"os='{system}'\narch='{arch}'\nwork_dir='/work'\nssh=['/usr/bin/false']\n")
        config.write_text("\n".join(entries))
        # Selection must use only the installed, authenticated generation.
        feed.rename(root / "offline")
        check = [current / "xt", "doctor", "--ssh", "--offline", "--json"]
        result = json.loads(run(*check))
        assert result["failed"] == 0 and len(result["workers"]) == len(workers)
        for row in result["workers"]:
            helper = row["helper"]
            assert helper["source"] == "signed release" and helper["evidence"] == "build_record"
            assert helper["sha256"] == checksums[row["target"]]
            print(row["target"], helper["sha256"], "verified offline")
        preflight = runpy.run_path(str(Path(__file__).resolve().parents[1] / "scripts/oracle-preflight.py"))
        check_workers = preflight["check_workers"]
        assert not check_workers((current / "xt").resolve(), tomllib.loads(config.read_text()), config)
        if args.config:
            cfg = args.config.resolve(strict=True)
            before = digest(cfg)
            result = json.loads(run(*check, cfg=cfg))
            assert result["offline"] and result["failed"] == 0 and result["workers"]
            assert digest(cfg) == before
            for row in result["workers"]:
                helper = row["helper"]
                print(row["target"], helper["source"], helper["sha256"])


if __name__ == "__main__":
    main()
