import contextlib
import io
from pathlib import Path
import struct
import tarfile
import tempfile
import unittest

from linux import check_static, pack


class Portable(unittest.TestCase):
    def test_static_platform_and_incomplete_or_dynamic_files(self):
        elf = bytearray(120)
        elf[:7] = b"\x7fELF\x02\x01\x01"
        struct.pack_into("<HH", elf, 16, 3, 183)
        struct.pack_into("<Q", elf, 32, 64)
        struct.pack_into("<HH", elf, 54, 56, 1)
        struct.pack_into("<I", elf, 64, 1)
        check_static(elf, "arm64")
        with self.assertRaises(ValueError):
            check_static(elf, "x64")
        for bad in [elf[:-1], elf[:16], b"x" + elf[1:]]:
            with self.assertRaises(ValueError):
                check_static(bad, "arm64")
        struct.pack_into("<H", elf, 18, 62)
        check_static(elf, "x64")
        struct.pack_into("<H", elf, 56, 2)
        elf.extend(bytes(56))
        struct.pack_into("<I", elf, 120, 3)
        with self.assertRaisesRegex(ValueError, "interpreter"):
            check_static(elf, "x64")

    def test_repeatable_unprivileged_archive_and_exclusive_destination(self):
        with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stdout(io.StringIO()):
            a, b = (Path(tmp) / f"{name}.tar.gz" for name in ("one", "two"))
            files = {"bin/xt": b"client", "libexec/crosstown/xtd-linux-x64": b"helper"}
            pack(files, a)
            pack(dict(reversed(list(files.items()))), b)
            self.assertEqual(a.read_bytes(), b.read_bytes())
            with self.assertRaises(FileExistsError):
                pack({"bin/xt":b"update"}, a)
            self.assertEqual(a.read_bytes(), b.read_bytes())
            with tarfile.open(a) as tar:
                self.assertEqual(tar.getmember("Crosstown/bin/xt").mode, 0o755)
                self.assertEqual(tar.getmember("Crosstown/libexec/crosstown/xtd-linux-x64").mode, 0o644)
                for entry in tar.getmembers():
                    self.assertTrue(entry.isfile())
                    self.assertEqual(entry.mtime, 0)
                    self.assertEqual(entry.uname, "")
                self.assertEqual(len(tar.extractfile("Crosstown/SHA256SUMS").read().splitlines()), 2)
