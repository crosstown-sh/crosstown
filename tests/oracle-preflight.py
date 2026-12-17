"""Exercise the cutover check without credentials, account access or a worker."""
from contextlib import redirect_stdout
import io
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import patch

preflight = runpy.run_path(str(Path(__file__).resolve().parents[1] / "scripts/oracle-preflight.py"))


class Helpers(unittest.TestCase):
    def test_require_native_helper_for_another_platform(self):
        with tempfile.TemporaryDirectory() as tmp, redirect_stdout(io.StringIO()):
            binary = Path(tmp, "xt")
            mac = bytes.fromhex("cffaedfe0c0000010000000002000000") + bytes(48)
            binary.with_name("xtd").write_bytes(mac)
            worker = {"kind": "ssh", "os": "linux", "arch": "arm64"}
            cfg = {"targets": {"worker": worker, "ci": {"kind": "github"}}}
            check = preflight["check_workers"]
            with patch("platform.system", return_value="Darwin"), patch("platform.machine", return_value="arm64"):
                self.assertEqual(check(binary, cfg), ["worker"])
                worker["os"] = "macos"
                self.assertEqual(check(binary, cfg), [])
                worker["os"] = "linux"
                helper = Path(tmp, "xtd-linux")
                worker["xtd_path"] = str(helper)
                self.assertEqual(check(binary, cfg), ["worker"])
                helper.touch()
                self.assertEqual(check(binary, cfg), ["worker"])
                helper.write_bytes(mac)
                self.assertEqual(check(binary, cfg), ["worker"])
                elf = bytearray(b"\x7fELF\x02\x01\x01" + bytes(57))
                elf[16] = 2
                elf[18] = 62
                helper.write_bytes(elf)
                self.assertEqual(check(binary, cfg), ["worker"])
                worker["arch"] = "x86_64"
                self.assertEqual(check(binary, cfg), [])
                for arch in ["aarch64", None, "unknown"]:
                    worker["arch"] = arch
                    self.assertEqual(check(binary, cfg), ["worker"])
                elf[18] = 183
                helper.write_bytes(elf)
                for arch in ["arm64", "aarch64"]:
                    worker["arch"] = arch
                    self.assertEqual(check(binary, cfg), [])
                worker["os"] = None
                self.assertEqual(check(binary, cfg), ["worker"])


if __name__ == "__main__":
    unittest.main()
