"""Package a private Linux x86-64 preview. No signing, activation or publication."""
import argparse
import hashlib
from pathlib import Path
import re
import tarfile
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
GUIDES = ("installed-worker", "direct-worker", "device-trust", "virtual-machines", "worker-queue")
FILES = [
    "examples/worker/crosstown-worker.service", "examples/worker/worker.toml", "examples/worker/target.toml",
    "examples/vm/provider.toml", "examples/vm/worker.toml", "examples/vm/99-crosstown.rules",
    "examples/vm/crosstown-guest", "examples/vm/crosstown-guest.service",
]


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def check(name, data):
    if data[:6] != b"\x7fELF\x02\x01" or data[18:20] != b"\x3e\x00":
        raise ValueError(f"{name} needs a Linux x86-64 ELF executable")
    if name == "xtd":
        version = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
        marker = f"crosstown/xtd-build/v1 linux x86_64 1 {version}\n".encode()
        if data.count(marker) != 1 or b"worker-service" not in data:
            raise ValueError("wrong worker build, platform, protocol or version")
    elif (ROOT / FILES[0]).read_bytes() not in data:
        raise ValueError("the client does not contain the current worker unit")


def guide(name):
    """Retain the relevant guides without copying unrelated pilot notes."""
    def rewrite(match):
        path = match[2].partition("#")[0]
        if not path or path.startswith("https://") or path in [f"{g}.md" for g in GUIDES]:
            return match[0]
        if path.startswith("../") and path[3:] in FILES:
            return match[0]
        return f"{match[1]} (see {path} in the checkout)"

    text = (ROOT / "docs" / f"{name}.md").read_text()
    return re.sub(r"!?\[([^\]\n]+)\]\(([^)\n]+)\)", rewrite, text)


def pack(source, out):
    with tempfile.TemporaryDirectory() as workspace:
        folder = Path(workspace) / "crosstown-worker"
        folder.mkdir()
        for name in ("xt", "xtd"):
            data = (source / name).read_bytes()
            check(name, data)
            (folder / name).write_bytes(data)
            (folder / name).chmod(0o755)
        for rel in FILES:
            p = folder / rel
            p.parent.mkdir(exist_ok=True, parents=True)
            p.write_bytes((ROOT / rel).read_bytes())
            if rel.endswith("/crosstown-guest"):
                p.chmod(0o755)
        (folder / "docs").mkdir()
        for name in GUIDES:
            (folder / "docs" / f"{name}.md").write_text(guide(name))
        (folder / "README.md").write_text(
            "# Linux worker preview\n\n"
            "Use a trusted x86-64 Linux KVM host. Run `sha256sum -c SHA256SUMS` before editing any files. "
            "Verify the archive digest independently. These are unsigned test builds.\n\n"
            "Start with the [installation guide](docs/installed-worker.md). "
            "Prepare private copies of `examples/worker/worker.toml` and `examples/vm/provider.toml` "
            "as `worker.toml` and `vm.toml` beside the binaries. No machine or account has been configured.\n"
        )
        paths = sorted(p for p in folder.rglob("*") if p.is_file())
        (folder / "SHA256SUMS").write_text("".join(f"{digest(p)}  {p.relative_to(folder)}\n" for p in paths))
        with tarfile.open(out, mode="x:gz") as archive:
            archive.add(folder, arcname=folder.name)
    print(f"{digest(out)}  {out.name}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    pack(args.binaries, args.output)
