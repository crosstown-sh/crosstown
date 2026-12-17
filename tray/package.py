"""Assemble a private installation from local release builds. No service changes."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import shutil
import sys

ROOT = Path(__file__).resolve().parents[1]


def target_dirs():
    """Cargo's output directories for the client programs and the tray.

    CARGO_TARGET_DIR moves both, to its standalone-check and tray folders.
    XT_TRAY_TARGET_DIR chooses the tray's on its own."""
    base = os.environ.get("CARGO_TARGET_DIR")
    client = Path(base, "standalone-check").absolute() if base else ROOT / "target/standalone-check"
    tray = os.environ.get("XT_TRAY_TARGET_DIR") or (base and str(Path(base, "tray")))
    return client, Path(tray).absolute() if tray else ROOT / "tray/target"


def layout(platform):
    if platform not in ("darwin", "linux", "win32"):
        raise ValueError("unsupported desktop")
    client, tray_dir = target_dirs()
    tray = "xt-tray.exe" if platform == "win32" else "xt-tray"
    files = {tray: tray_dir / "release" / tray}
    if platform != "win32":
        for name in ("xt", "xtd"):
            files[name] = client / "release" / name
    if platform == "darwin":
        files = {"Contents/MacOS/" + name: src for name, src in files.items()}
        for resource in ("Crosstown.icns", "Assets.car"):
            files["Contents/Resources/" + resource] = ROOT / "assets" / resource
        files["Contents/Info.plist"] = plistlib.dumps({
            "CFBundleIconFile": "Crosstown",
            "CFBundleIconName": "Crosstown",
            "CFBundleIdentifier": "io.crosstown.tray",
            "CFBundlePackageType": "APPL",
            "CFBundleName": "Crosstown",
            "CFBundleExecutable": tray,
            "CFBundleVersion": "1",
            "CFBundleShortVersionString": "0.1.0",
            "LSUIElement": True,
        })
        return "Crosstown.app", files, "Contents/Resources/installation.json"
    return "Crosstown", files, "installation.json"


def fingerprint(path):
    if path.is_symlink() or not path.is_file():
        raise ValueError(f"expected regular file at {path}")
    with path.open("rb") as stream:
        digest = hashlib.sha256()
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
        return digest.hexdigest()


def receipt(root, files):
    return {"format": "crosstown-desktop-1",
            "files": {name: fingerprint(root / name) for name in files}}


def install(parent, platform=sys.platform):
    name, files, marker = layout(platform)
    for src in files.values():
        if isinstance(src, Path):
            fingerprint(src)
    root = parent / name
    root.mkdir(mode=0o700)  # Deliberately exclusive. Never upgrade in place.
    for name, src in files.items():
        dest = root / name
        dest.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(src, bytes):
            dest.write_bytes(src)
        else:
            shutil.copy(src, dest)
    mark = root / marker
    mark.parent.mkdir(parents=True, exist_ok=True)
    with mark.open("x", encoding="utf8") as stream:
        json.dump(receipt(root, files), stream, indent=2)
    return root


def uninstall(parent, platform=sys.platform):
    name, files, marker = layout(platform)
    root = parent / name
    # Earlier bundles had either no icon or only the legacy icon. The
    # original receipt must still match every file, including Info.plist.
    if platform == "darwin":
        if not (root / "Contents/Resources/Assets.car").exists():
            files.pop("Contents/Resources/Assets.car")
            if not (root / "Contents/Resources/Crosstown.icns").exists():
                files.pop("Contents/Resources/Crosstown.icns")
    paths = [root / rel for rel in [*files, marker]]
    dirs = {p for path in paths for p in path.parents if p == root or root in p.parents}
    # Paths are derived from the platform layout, never from the receipt.
    for folder in sorted(dirs, key=lambda p: len(p.parts)):
        if (folder.is_symlink() or getattr(folder, "is_junction", lambda: False)()
                or not folder.is_dir() or not set(folder.iterdir()) <= dirs.union(paths)):
            raise ValueError(f"unexpected folder or contents at {folder}")
    mark = root / marker
    if (mark.is_symlink() or not mark.is_file() or mark.stat().st_size > 4096
            or json.loads(mark.read_text(encoding="utf8")) != receipt(root, files)):
        raise ValueError(f"changed or unrecognised installation at {root}")
    for path in paths:
        path.unlink()
    for folder in sorted(dirs, key=lambda p: len(p.parts), reverse=True):
        folder.rmdir()
    return root


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["install", "uninstall"])
    parser.add_argument("--into", required=True, type=Path, help="existing directory owned by you")
    args = parser.parse_args()
    operation = install if args.action == "install" else uninstall
    try:
        print(operation(args.into.resolve(strict=True)))
    except (ValueError, OSError) as exc:
        sys.exit(str(exc))
