"""Sign a verified preview, check a Developer ID ZIP, explicitly submit it or staple it."""
import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import stat
import subprocess
import tempfile
import zipfile

from macos import PROGRAMS, bundle_cpu, check_bundle, check_distribution, developer_identity, invoke, sign_archive, worker_pins


def extract(archive, dest):
    # Accept only the output tree of the desktop packager. In particular,
    # never send a source checkout or unrelated sidecar to Apple's service.
    files = {"Info.plist", "_CodeSignature/CodeResources", "Resources/Assets.car", "Resources/Credits.txt",
             "Resources/Crosstown.icns"}
    files.update("MacOS/" + name for name in PROGRAMS)
    optional = {f"Resources/Workers/xtd-linux-{cpu}" for cpu in ("arm64", "x64")}
    allowed = {"Crosstown.app/Contents/" + name for name in files | optional}
    allowed.update(str(parent) + "/" for path in list(allowed) for parent in Path(path).parents if parent != Path("."))
    seen = set()
    with zipfile.ZipFile(archive) as z:
        for entry in z.infolist():
            mode = entry.external_attr >> 16
            if (entry.filename not in allowed or entry.filename in seen
                    or not (stat.S_ISDIR(mode) if entry.is_dir() else stat.S_ISREG(mode))):
                raise ValueError("unexpected entry in candidate ZIP")
            seen.add(entry.filename)
    if not all("Crosstown.app/Contents/" + name in seen for name in files):
        raise ValueError("incomplete candidate ZIP")
    invoke("/usr/bin/ditto", "-x", "-k", archive, dest)
    return dest / "Crosstown.app", optional


def verify_contents(app, optional):
    contents = app / "Contents"
    version = plistlib.loads((contents / "Info.plist").read_bytes())["CFBundleShortVersionString"]
    workers = {Path(path).name.removeprefix("xtd-"): contents / path for path in optional if (contents / path).exists()}
    pins = worker_pins(workers, version)
    check_bundle(app, pins)
    return app, pins


def inspect(archive, dest, team):
    app, optional = extract(archive, dest)
    check_distribution(app, team)
    return verify_contents(app, optional)


def checked_preview(archive, expected, stage):
    # Work only from the private snapshot taken by main. A digest of a trusted,
    # tested preview is required before extraction or executing any tools in it.
    with archive.open("rb") as f:
        if hashlib.file_digest(f, "sha256").hexdigest() != expected:
            raise ValueError("preview ZIP does not match its approved SHA-256")
    app, optional = extract(archive, stage)
    invoke("/usr/bin/codesign", "--verify", "--deep", "--strict", app)
    return verify_contents(app, optional)


def xcode_archive(archive, expected, output, team):
    """Give Organizer a separate copy with the publisher selected."""
    if not re.fullmatch("[A-Z0-9]{10}", team):
        raise ValueError("expected an Apple Team ID")
    if output.suffix != ".xcarchive" or os.path.lexists(output):
        raise ValueError("choose a new .xcarchive destination")
    with tempfile.TemporaryDirectory(dir=output.parent) as tmp:
        stage = Path(tmp)
        app, _ = checked_preview(archive, expected, stage)
        meta = plistlib.loads((app / "Contents/Info.plist").read_bytes())
        properties = {key: meta[key] for key in ("CFBundleIdentifier", "CFBundleShortVersionString", "CFBundleVersion")}
        properties.update(ApplicationPath="Applications/Crosstown.app", Architectures=[bundle_cpu(app)], Team=team,
                          IconPaths=["Applications/Crosstown.app/Contents/Resources/Crosstown.icns"])
        info = dict(ArchiveVersion=2, ApplicationProperties=properties, Name="Crosstown", SchemeName="Crosstown",
                    CreationDate=datetime.now(timezone.utc).replace(tzinfo=None))
        folder = stage / "archive"
        apps = folder / "Products/Applications"
        apps.mkdir(parents=True)
        app.rename(apps / app.name)
        (folder / "Info.plist").write_bytes(plistlib.dumps(info))
        folder.rename(output)
    print("Prepared for Xcode Organizer", output)


def sign_preview(archive, expected, output, team, selector=None):
    if output.suffix != ".zip" or os.path.lexists(output):
        raise ValueError("choose a new Developer ID candidate ZIP")
    with tempfile.TemporaryDirectory(dir=output.parent) as tmp:
        app, pins = checked_preview(archive, expected, Path(tmp))
        identity, actual = developer_identity(selector or team)
        if actual != team:
            raise ValueError("the signing identity belongs to a different team")
        sign_archive(app, output, pins, identity, team)


def submit(candidate, profile):
    if not profile or profile.startswith("-"):
        raise ValueError("supply a notarytool Keychain profile")
    # Preserve the submission ID even if waiting for Apple later times out.
    result = json.loads(invoke("/usr/bin/xcrun", "notarytool", "submit", candidate,
                               "--keychain-profile", profile, "--output-format", "json", "--no-progress"))
    print("Submitted", result["id"], flush=True)
    verdict = json.loads(invoke("/usr/bin/xcrun", "notarytool", "wait", result["id"],
                                "--keychain-profile", profile, "--timeout", "30m", "--output-format", "json"))
    if verdict.get("status") != "Accepted":
        raise ValueError("Apple has not accepted this submission. Check notarytool log before retrying.")
    print("Accepted. Staple this same candidate to make the final ZIP.")


def staple(app, pins, team, output):
    if output.suffix != ".zip" or os.path.lexists(output):
        raise ValueError("choose a new output ZIP")
    invoke("/usr/bin/xcrun", "stapler", "staple", app)
    release_zip(app, pins, team, output)


def release_zip(app, pins, team, output):
    with tempfile.TemporaryDirectory(dir=output.parent) as tmp:
        stage = Path(tmp)
        archive = stage / "release.zip"
        invoke("/usr/bin/ditto", "-c", "-k", "--keepParent", app, archive)
        invoke("/usr/bin/ditto", "-x", "-k", archive, stage / "restored")
        restored = stage / "restored/Crosstown.app"
        check_distribution(restored, team)
        check_bundle(restored, pins)
        invoke("/usr/bin/xcrun", "stapler", "validate", restored)
        invoke("/usr/bin/syspolicy_check", "distribution", restored)
        with archive.open("rb") as f:
            checksum = hashlib.file_digest(f, "sha256").hexdigest()
        os.link(archive, output)
        print(f"{checksum}  {output.name}")


def compare_export(preview, exported, stage):
    # Signing replaces the manifest, embeds signatures in all three Mach-O
    # files and can add a notarisation ticket. Compare unsigned copies only.
    def files(app):
        paths = set()
        for item in app.rglob("*"):
            if item.is_symlink() or not (item.is_file() or item.is_dir()):
                raise ValueError("unexpected link or special file in Xcode export")
            if item.is_file():
                paths.add(item.relative_to(app).as_posix())
        return paths

    arch = bundle_cpu(preview)
    if bundle_cpu(exported) != arch:
        raise ValueError("Xcode changed the Mac architecture")
    expected = files(preview)
    if files(exported) - {"Contents/CodeResources"} != expected:
        raise ValueError("Xcode export file list differs from the approved preview")
    for name in sorted(expected - {"Contents/_CodeSignature/CodeResources"}):
        before, after = preview / name, exported / name
        if name.startswith("Contents/MacOS/"):
            # Removing a signature alone retains the page-rounded __LINKEDIT
            # VM size. Equalise the allocated signature space on scratch copies
            # so an Apple timestamp and certificate chain don't change the hash.
            for source, name_out in ((before, "original"), (after, "exported")):
                invoke("/usr/bin/xcrun", "codesign_allocate", "-i", source, "-a", arch,
                       "65536", "-o", stage / name_out)
            before, after = stage / "original", stage / "exported"
            for binary in (before, after):
                invoke("/usr/bin/codesign", "--remove-signature", binary)
        with before.open("rb") as left, after.open("rb") as right:
            if hashlib.file_digest(left, "sha256").digest() != hashlib.file_digest(right, "sha256").digest():
                raise ValueError(f"Xcode export changed {name}")


def package_export(archive, expected, source, team, output):
    if source.name != "Crosstown.app" or source.is_symlink() or not source.is_dir():
        raise ValueError("choose the exported Crosstown.app")
    if output.suffix != ".zip" or os.path.lexists(output) or source.resolve() in output.resolve().parents:
        raise ValueError("choose a new output ZIP outside the app")
    with tempfile.TemporaryDirectory(dir=output.parent) as tmp:
        stage = Path(tmp)
        original, pins = checked_preview(archive, expected, stage / "tested")
        app = stage / "Crosstown.app"
        invoke("/usr/bin/ditto", source, app)
        check_distribution(app, team)
        compare_export(original, app, stage)
        invoke("/usr/bin/xcrun", "stapler", "validate", app)
        release_zip(app, pins, team, output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate", type=Path, help="trusted ZIP from tray/macos.py")
    parser.add_argument("--team", required=True, help="expected Apple Team ID")
    parser.add_argument("--sha256", help="approved preview digest for signing or preparing an Xcode archive")
    parser.add_argument("--identity", help="exact identity or fingerprint for --sign-preview")
    action = parser.add_mutually_exclusive_group()
    action.add_argument("--xcode-archive", metavar="OUTPUT", type=Path,
                        help="prepare a verified preview for Xcode Organizer, without signing or submitting")
    action.add_argument("--sign-preview", metavar="OUTPUT", type=Path,
                        help="sign this tested preview with Developer ID without recompiling or submitting")
    action.add_argument("--package-export", nargs=2, metavar=("APP", "ZIP"), type=Path,
                        help="verify the notarised Organizer app against the tested preview and write a release ZIP")
    action.add_argument("--submit", metavar="PROFILE", help="upload to Apple with this notarytool Keychain profile")
    action.add_argument("--staple", metavar="OUTPUT", type=Path, help="retrieve the ticket and save a new verified ZIP")
    args = parser.parse_args()
    if bool(args.sha256) != bool(args.sign_preview or args.xcode_archive or args.package_export):
        parser.error("provide --sha256 only and always for operations starting with a tested preview")
    if not args.sign_preview and args.identity is not None:
        parser.error("--identity requires --sign-preview")
    if args.candidate.is_symlink() or not args.candidate.is_file() or args.candidate.suffix != ".zip":
        parser.error("expected a regular candidate ZIP")
    with tempfile.TemporaryDirectory() as tmp:
        stage = Path(tmp)
        candidate = stage / "candidate.zip"
        shutil.copyfile(args.candidate, candidate)
        if args.xcode_archive:
            return xcode_archive(candidate, args.sha256, args.xcode_archive.absolute(), args.team)
        if args.sign_preview:
            return sign_preview(candidate, args.sha256, args.sign_preview.absolute(), args.team, args.identity)
        if args.package_export:
            app, output = args.package_export
            return package_export(candidate, args.sha256, app, args.team, output.absolute())
        app, pins = inspect(candidate, stage / "input", args.team)
        with candidate.open("rb") as f:
            print("Verified candidate", hashlib.file_digest(f, "sha256").hexdigest(), flush=True)
        if args.submit is not None:
            submit(candidate, args.submit)
        elif args.staple:
            staple(app, pins, args.team, args.staple.absolute())


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as err:
        if err.cmd[0] == "/usr/bin/codesign":
            raise SystemExit("Code signing check failed. Verify the app, Developer ID identity and team.") from None
        raise SystemExit(str(err)) from None
    except (ValueError, OSError, zipfile.BadZipFile) as err:
        raise SystemExit(str(err)) from None
