import os
import plistlib
import tempfile
from pathlib import Path
import unittest
from unittest.mock import patch
import package


class Package(unittest.TestCase):
    def setUp(self):
        hermetic = patch.dict(os.environ)
        hermetic.start()
        self.addCleanup(hermetic.stop)
        os.environ.pop("CARGO_TARGET_DIR", None)
        os.environ.pop("XT_TRAY_TARGET_DIR", None)

    def test_cargo_target_dir_moves_every_program(self):
        self.assertEqual(package.layout("linux")[1]["xt"], package.ROOT / "target/standalone-check/release/xt")
        self.assertEqual(package.layout("linux")[1]["xt-tray"], package.ROOT / "tray/target/release/xt-tray")
        with tempfile.TemporaryDirectory() as tmp:
            os.environ["CARGO_TARGET_DIR"] = tmp
            files = package.layout("darwin")[1]
            self.assertEqual(files["Contents/MacOS/xt"], Path(tmp, "standalone-check/release/xt"))
            self.assertEqual(files["Contents/MacOS/xt-tray"], Path(tmp, "tray/release/xt-tray"))
            os.environ["XT_TRAY_TARGET_DIR"] = tmp + "-tray"
            self.assertEqual(package.layout("darwin")[1]["Contents/MacOS/xt-tray"], Path(tmp + "-tray/release/xt-tray"))

    def test_earlier_mac_bundles_require_their_original_receipt(self):
        for legacy_icon in (False, True):
            with self.subTest(legacy_icon=legacy_icon), tempfile.TemporaryDirectory() as tmp:
                base = Path(tmp)
                name, files, marker = package.layout("darwin")
                files.pop("Contents/Resources/Assets.car")
                if not legacy_icon:
                    files.pop("Contents/Resources/Crosstown.icns")
                files = {path: b"previous version" for path in files}
                with patch.object(package, "layout", return_value=(name, files, marker)):
                    root = package.install(base, "darwin")
                package.uninstall(base, "darwin")
                self.assertFalse(root.exists())

    def test_install_is_private_exclusive_and_reversible(self):
        for platform in ("linux", "darwin", "win32"):
            with self.subTest(platform=platform), tempfile.TemporaryDirectory() as tmp:
                base = Path(tmp)
                with patch.object(package, "ROOT", base):
                    for src in package.layout(platform)[1].values():
                        if isinstance(src, Path):
                            src.parent.mkdir(parents=True, exist_ok=True)
                            src.write_text(src.name)
                    original = base / "xt"
                    original.write_text("in use")
                    root = package.install(base, platform)
                    with self.assertRaises(FileExistsError):
                        package.install(base, platform)
                    bins = root
                    if platform == "darwin":
                        info = plistlib.loads((root / "Contents/Info.plist").read_bytes())
                        self.assertEqual(info["CFBundleExecutable"], "xt-tray")
                        self.assertTrue(info["LSUIElement"])
                        self.assertEqual(info["CFBundleIconName"], "Crosstown")
                        self.assertEqual(info["CFBundleIconFile"], "Crosstown")
                        for resource in ("Crosstown.icns", "Assets.car"):
                            icon = root / "Contents/Resources" / resource
                            expected = (base / "assets" / resource).read_bytes()
                            self.assertEqual(icon.read_bytes(), expected)
                            icon.unlink()
                            with self.assertRaises(ValueError):
                                package.uninstall(base, platform)
                            icon.write_bytes(expected)
                        bins = root / "Contents/MacOS"
                    if platform == "win32":
                        self.assertEqual({p.name for p in bins.iterdir()}, {"xt-tray.exe", "installation.json"})
                    else:
                        self.assertTrue((bins / "xtd").exists())
                    foreign = bins / "extra"
                    foreign.write_text("unrelated")
                    with self.assertRaises(ValueError):
                        package.uninstall(base, platform)
                    foreign.unlink()
                    exe = bins / ("xt-tray.exe" if platform == "win32" else "xt-tray")
                    exe.write_text("modified")
                    with self.assertRaises(ValueError):
                        package.uninstall(base, platform)
                    exe.write_text(exe.name)
                    package.uninstall(base, platform)
                    self.assertFalse(root.exists())
                    self.assertEqual(original.read_text(), "in use")


if __name__ == "__main__":
    unittest.main()
