"""Check the mixed Mac ZIP offline, including a damaged disposable copy."""
import hashlib
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile
import tomllib
from unittest.mock import patch


def test_archive(archive):
    with tempfile.TemporaryDirectory(prefix="xt-app-") as tmp:
        home = Path(tmp).resolve()
        dest = home / "Test's Applications"
        subprocess.run(["/usr/bin/ditto", "-x", "-k", archive, dest], check=True)
        app = dest / "Crosstown.app"
        subprocess.run(["/usr/bin/codesign", "--verify", "--deep", "--strict", app], check=True)
        client = app / "Contents/MacOS/xt"
        resources = app / "Contents/Resources/Workers"
        config = home / "targets.toml"
        env = dict(HOME=str(home), PATH="/usr/bin:/bin", XT_CONFIG=str(config), XT_STATE_DIR=str(home / "state"))
        rows = []
        for target, arch in [("intel", "x86_64"), ("arm", "aarch64")]:
            rows.append(f"[targets.{target}]\nkind='ssh'\nhost='unused.invalid'\nwork_dir='/tmp/work'\n"
                        f"os='linux'\narch='{arch}'\nssh=['/usr/bin/false']\n")
        config.write_text("\n".join(rows))

        def check(bad=False):
            proc = subprocess.run([client, "doctor", "--ssh", "--offline", "--json"],
                                  cwd=home, env=env, capture_output=True, timeout=30)
            assert proc.returncode == int(bad), proc.stderr
            report = json.loads(proc.stdout)
            assert report["offline"] and report["failed"] == int(bad)
            results = {row["target"]: row for row in report["workers"]}
            assert set(results) == {"arm", "intel"}
            assert results["intel"]["helper"]["source"] == "app bundle"
            if bad:
                assert "error" in results["arm"]
            return results["arm"]

        assert check()["helper"]["source"] == "app bundle"
        preflight = runpy.run_path(str(Path(__file__).resolve().parents[1] / "scripts/oracle-preflight.py"))
        with patch.dict(os.environ, env, clear=True):
            assert not preflight["check_workers"](client, tomllib.loads(config.read_text()), config)
        original = resources / "xtd-linux-arm64"
        backup = home / "xtd"
        shutil.copyfile(original, backup)
        backup.chmod(0o700)
        data = bytearray(original.read_bytes())
        data[-1] ^= 1
        original.write_bytes(data)
        env["XT_APP_WORKER_PINS"] = json.dumps({"linux-arm64": {
            "length": len(data), "sha256": hashlib.sha256(data).hexdigest()}})
        assert "digest" in check(True)["error"]
        original.unlink()
        check(True)
        original.symlink_to(backup)
        check(True)
        with config.open("a") as cfg:
            cfg.write(f"xtd_path={json.dumps(str(backup))}\n")
        assert check()["helper"]["source"] == "xtd_path"
        print("Moved bundle, preflight, corrupt, missing and linked workers, and explicit override passed offline.")


if __name__ == "__main__":
    if not __debug__ or len(sys.argv) != 2:
        raise SystemExit("Usage: python3 tests/standalone-app.py <trusted private Mac ZIP>")
    test_archive(Path(sys.argv[1]).resolve(strict=True))
