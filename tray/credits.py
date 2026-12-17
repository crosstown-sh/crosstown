"""Build Credits.txt: Crosstown's licence and the licences of everything a package bundles."""
import json
import re
from pathlib import Path
import subprocess

from package import ROOT

FONTS = ROOT / "src/api/fonts/credits.txt"
MIT = ROOT / "LICENSE-MIT"
APACHE = ROOT / "LICENSE-APACHE"
LICENCE_FILE = re.compile(r"(licen[cs]e|copying|notice|unlicense)", re.I)
RULE = "-" * 79


def mit_terms():
    """The MIT permission notice, without Crosstown's copyright line."""
    text = MIT.read_text()
    return text[text.index("Permission is hereby granted"):].strip()


def shipped(manifest, target):
    """Registry crates compiled into the programs of one manifest for one target."""
    out = subprocess.run(["cargo", "metadata", "--format-version", "1", "--locked",
                          "--manifest-path", str(ROOT / manifest), "--filter-platform", target],
                         cwd=ROOT, stdout=subprocess.PIPE, check=True, text=True).stdout
    meta = json.loads(out)
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    root = meta["resolve"]["root"]
    seen, stack = {root}, [root]
    while stack:
        for dep in nodes[stack.pop()]["deps"]:
            # Build and dev dependencies don't end up in a program.
            if dep["pkg"] not in seen and any(kind["kind"] is None for kind in dep["dep_kinds"]):
                seen.add(dep["pkg"])
                stack.append(dep["pkg"])
    return [packages[i] for i in seen if packages[i]["source"]]


def standard_text(package):
    """The licence a crate grants when its source package carries no licence file."""
    choices = re.split(r"\s+OR\s+|/", package["license"] or "")
    authors = ", ".join(re.sub(r"\s*<[^>]*>", "", a) for a in package["authors"]) or f"the {package['name']} authors"
    if "MIT" in choices:
        return f"MIT License\n\nCopyright (c) {authors}\n\n{mit_terms()}"
    if "Apache-2.0" in choices:
        return APACHE.read_text()
    raise ValueError(f"{package['name']} {package['version']} has no licence file and no standard text for "
                     f"{package['license']!r}; add its licence to tray/credits.py")


def crate_texts(packages):
    """Map each distinct licence text to the crates that carry it.

    The first copy seen is the one printed, so callers pass crates in a stable order."""
    texts = {}
    for package in packages:
        folder = Path(package["manifest_path"]).parent
        files = sorted(f for f in folder.iterdir() if f.is_file() and LICENCE_FILE.match(f.name))
        if package.get("license_file"):
            files.append(folder / package["license_file"])
        bodies = [f.read_text(errors="replace") for f in files] or [standard_text(package)]
        for body in bodies:
            # Copies of a licence often differ only in wrapping and indentation.
            text, users = texts.setdefault(" ".join(body.split()), (body.strip(), set()))
            users.add(f"{package['name']} {package['version']}")
    return dict(texts.values())


def credits(version, builds):
    """Credits.txt for a package holding the programs built from each (manifest, target) pair."""
    packages = {}
    for manifest, target in builds:
        for package in shipped(manifest, target):
            packages[package["id"]] = package
    crates = sorted(packages.values(), key=lambda p: (p["name"], p["version"]))
    texts = crate_texts(crates)
    sections = [
        f"Crosstown {version}\n\n"
        "Crosstown is licensed under either of the Apache License, Version 2.0 or the MIT licence,\n"
        "at your option. Both texts follow. After them come the licences of the fonts, the Rust\n"
        "standard library and the Rust crates in this package.",
        "Crosstown: MIT licence\n\n" + MIT.read_text().strip(),
        "Crosstown: Apache License, Version 2.0\n\n" + APACHE.read_text().strip(),
        FONTS.read_text().strip(),
        "The Rust standard library\n\n"
        "The programs include the Rust standard library, used under the MIT licence:\n\n"
        "Copyright (c) The Rust Project Contributors\n\n" + mit_terms(),
    ]
    if any("linux-musl" in target for _, target in builds):
        sections.append(
            "musl\n\n"
            "The Linux programs are statically linked with musl, used under the MIT licence:\n\n"
            "Copyright (c) 2005-2020 Rich Felker, et al.\n\n" + mit_terms())
    sections.append("Rust crates\n\n" + "\n".join(
        f"{p['name']} {p['version']} ({p['license'] or 'see its licence file'})" for p in crates))
    for body, users in sorted(texts.items(), key=lambda item: sorted(item[1])):
        sections.append("Used by " + ", ".join(sorted(users)) + "\n\n" + body)
    return ("\n\n" + RULE + "\n\n").join(sections).encode() + b"\n"
