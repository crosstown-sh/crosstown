"""Release flow tests never submit a build, access the Keychain or sign code."""
from pathlib import Path
import stat
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import macos
import notarize


class Release(unittest.TestCase):
    @patch("builtins.print")
    @patch("macos.invoke")
    def test_local_signing_check(self, invoke, output):
        team = "ABCDE12345"
        development = f'  1) {"A"*40} "Apple Development: Person ({team})"'
        distribution = f'  2) {"B"*40} "Developer ID Application: Team ({team})"'
        invoke.side_effect = ["notarytool", "stapler", development]
        with self.assertRaisesRegex(ValueError, "No valid Developer ID Application"):
            macos.signing_check()
        self.assertEqual([call.args for call in invoke.call_args_list], [
            ("/usr/bin/xcrun", "--find", "notarytool"),
            ("/usr/bin/xcrun", "--find", "stapler"),
            ("/usr/bin/security", "find-identity", "-v", "-p", "codesigning"),
        ])
        invoke.side_effect = ["notarytool", "stapler", development + "\n" + distribution]
        macos.signing_check()
        output.assert_any_call("Developer ID Application identity found for team", team)
        multiple = distribution + "\n" + distribution.replace("B"*40, "C"*40)
        invoke.side_effect = ["notarytool", "stapler", multiple] * 2
        with self.assertRaisesRegex(ValueError, "Several"):
            macos.signing_check()
        macos.signing_check("B"*40)

    @patch("macos.invoke")
    def test_exact_signing_identity(self, invoke):
        a, b, team = "A" * 40, "B" * 40, "ABCDE12345"
        name = f"Developer ID Application: Team ({team})"
        invoke.return_value = f'  1) {a} "Apple Development: Dev ({team})"\n  2) {b} "{name}"'
        for selection in (b.lower(), name, team):
            self.assertEqual(macos.developer_identity(selection), (b, team))
        for selection in (a, "", "Team", "Developer ID Application"):
            with self.assertRaises(ValueError):
                macos.developer_identity(selection)
        invoke.return_value += f'\n 3) {a} "{name}"'
        with self.assertRaises(ValueError):
            macos.developer_identity(team)

    @patch("notarize.invoke")
    def test_rejects_extraneous_files_before_extraction(self, invoke):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "app.zip"
            with zipfile.ZipFile(path, "w") as z:
                z.writestr("targets.toml", "private")
            with self.assertRaisesRegex(ValueError, "unexpected entry"):
                notarize.inspect(path, Path(tmp), "ABCDE12345")
        invoke.assert_not_called()

    @patch("notarize.invoke")
    def test_candidate_must_carry_the_font_credits(self, invoke):
        required = ["Info.plist", "_CodeSignature/CodeResources", "Resources/Assets.car", "Resources/Credits.txt",
                    "Resources/Crosstown.icns", "MacOS/xt", "MacOS/xtd", "MacOS/xt-tray"]

        def candidate(path, names):
            with zipfile.ZipFile(path, "w") as z:
                for name in names:
                    info = zipfile.ZipInfo("Crosstown.app/Contents/" + name)
                    info.external_attr = (stat.S_IFREG | 0o644) << 16
                    z.writestr(info, "x")

        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "app.zip"
            candidate(path, [name for name in required if name != "Resources/Credits.txt"])
            with self.assertRaisesRegex(ValueError, "incomplete"):
                notarize.extract(path, Path(tmp) / "out")
            invoke.assert_not_called()
            candidate(path, required)
            notarize.extract(path, Path(tmp) / "out")
            invoke.assert_called_once()

    @patch("builtins.print", new=lambda *args, **kwargs: None)
    @patch("notarize.invoke")
    def test_waits_for_the_exact_submission_and_never_retries(self, invoke):
        invoke.side_effect = ['{"id":"submission"}', '{"status":"Invalid"}']
        with self.assertRaises(ValueError):
            notarize.submit(Path("candidate.zip"), "profile")
        self.assertEqual(invoke.call_count, 2)
        self.assertEqual(invoke.call_args_list[0].args[2:5], ("submit", Path("candidate.zip"), "--keychain-profile"))
        self.assertEqual(invoke.call_args_list[1].args[2:5], ("wait", "submission", "--keychain-profile"))

    @patch("builtins.print", new=lambda *args, **kwargs: None)
    @patch("notarize.check_bundle")
    @patch("notarize.check_distribution")
    @patch("notarize.invoke")
    def test_only_release_a_rechecked_stapled_archive(self, invoke, distribution, bundle):
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "release.zip"

            def fake(*args):
                if "-c" in args:
                    args[-1].write_bytes(b"stapled")
                if "distribution" in args and fail:
                    raise ValueError("distribution refused")

            invoke.side_effect = fake
            fail = True
            with self.assertRaisesRegex(ValueError, "refused"):
                notarize.staple(Path("app"), {}, "ABCDE12345", output)
            self.assertFalse(output.exists())
            fail = False
            notarize.staple(Path("app"), {}, "ABCDE12345", output)
            self.assertEqual(output.read_bytes(), b"stapled")
            self.assertEqual(distribution.call_count, 2)
            self.assertEqual(bundle.call_count, 2)
            self.assertIn("restored/Crosstown.app", str(bundle.call_args.args[0]))
            self.assertEqual(invoke.call_args_list[-2].args[2], "validate")
            self.assertEqual(invoke.call_args_list[-1].args[1], "distribution")
            with self.assertRaises(ValueError):
                notarize.staple(Path("app"), {}, "ABCDE12345", output)
