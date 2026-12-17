import hashlib
from pathlib import Path
import tempfile
import unittest

from unittest.mock import patch

from macos import PROGRAMS, bundle_cpu, worker_pins


class MacArchitectures(unittest.TestCase):
    @patch("macos.invoke")
    def test_all_three_programs_must_have_one_common_cpu(self, invoke):
        with tempfile.TemporaryDirectory() as tmp:
            app = Path(tmp)
            binaries = app / "Contents/MacOS"
            binaries.mkdir(parents=True)
            for name in PROGRAMS:
                (binaries / name).touch(mode=0o700)
            for cpu in ("x86_64", "arm64"):
                invoke.return_value = cpu
                self.assertEqual(bundle_cpu(app), cpu)
            for cpus in [["arm64", "x86_64", "arm64"], ["i386"] * 3, ["arm64 x86_64"] * 3]:
                invoke.side_effect = cpus
                with self.assertRaisesRegex(ValueError, "matching Mac architecture"):
                    bundle_cpu(app)


class WorkerInputs(unittest.TestCase):
    def test_require_matching_elf_and_unique_build_record(self):
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / "xtd"
            elf = b"\x7fELF\x02\x01\x01" + bytes(9) + b"\x03\x00\xb7\x00" + bytes(44)
            record = b"crosstown/xtd-build/v1 linux aarch64 1 0.1.0\n"
            data = elf + record
            binary.write_bytes(data)
            expected = {"length": len(data), "sha256": hashlib.sha256(data).hexdigest()}
            self.assertEqual(worker_pins({"linux-arm64": binary}, "0.1.0"), {"linux-arm64": expected})
            for key, version in [("linux-x64", "0.1.0"), ("linux-arm64", "0.1.1"), ("../xtd", "0.1.0")]:
                with self.assertRaises(ValueError):
                    worker_pins({key: binary}, version)
            link = Path(tmp) / "link"
            link.symlink_to(binary)
            with self.assertRaises(ValueError):
                worker_pins({"linux-arm64": link}, "0.1.0")
            for bad in [data + record, elf, b"X" + data[1:], data.replace(b"\xb7", b"\x3e"),
                        data.replace(b" 1 ", b" 2 "), data.replace(b"aarch64", b"x86_64")]:
                binary.write_bytes(bad)
                with self.assertRaises(ValueError):
                    worker_pins({"linux-arm64": binary}, "0.1.0")


if __name__ == "__main__":
    unittest.main()
