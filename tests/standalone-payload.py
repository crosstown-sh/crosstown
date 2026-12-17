"""Check packaged source modes, including private dependencies and binary LFS data."""
from hashlib import sha256
import os
from pathlib import Path
import subprocess
import tempfile

project = Path(__file__).resolve().parents[1]
xt = Path(os.environ.get("XT_TEST_BINS", project / "target/standalone-check/release")).resolve() / "xt"

with tempfile.TemporaryDirectory(prefix="xt-payload-") as name:
    root = Path(name).resolve()
    repo = root / "repo"
    dep = root / "private"
    repo.mkdir()
    dep.mkdir()
    config = root / "targets.toml"
    config.write_text(f'''[targets.here]
kind = "local"
auto = false
slots = 1
[targets.box]
kind = "ssh"
host = "placeholder.invalid"
work_dir = "{root / 'worker'}"
ssh = ["{project / 'tests/fake-ssh'}"]
slots = 1
''')
    env = dict(HOME=str(root), PATH="/usr/bin:/bin", TMPDIR=str(root), SHELL="/bin/sh",
               XT_CONFIG=str(config), XT_STATE_DIR=str(root / "state"), GIT_CONFIG_NOSYSTEM="1")

    def run(*args, cwd=repo):
        result = subprocess.run(args, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                                capture_output=True, text=True, timeout=45)
        assert result.returncode == 0, (args, result.stderr)
        return result.stdout.strip()

    def git(directory, *args):
        return run("git", "-c", "user.name=fixture", "-c", "user.email=test@example.invalid",
                   *args, cwd=directory)

    # A host can serve preinstalled commands without having a working copy
    # or Git. Trace the tools used both by the client and the SSH fixture.
    tools = root / "bin"
    tools.mkdir()
    for tool in ("git", "jj"):
        stub = tools / tool
        stub.write_text('#!/bin/sh\necho "$0" >> "$HOME/unexpected-tool"\nexit 91\n')
        stub.chmod(0o700)
    original_path = env["PATH"]
    env["PATH"] = str(tools) + ":" + original_path
    worker = root / "worker/repo/s1/machine"
    worker.mkdir(parents=True)
    (worker / "diagnostics").write_text("ready")
    (repo / "diagnostics").write_text("caller")
    args = ("--no-source", "--workspace", "repo")
    assert run(xt, "run", "-t", "here", *args, "--", "cat diagnostics") == "caller"
    lease = run(xt, "lease", "-t", "box", *args, "--ttl", "1m")
    try:
        assert run(xt, "exec", lease, "--", "cat diagnostics") == "ready"
        run(xt, "exec", lease, "--", "echo worker > result")
        run(xt, "exec", lease, "--fetch", "result", "--out", root / "collected",
            "--", "test -z \"$XT_COMMIT\" && test \"$XT_DIRTY\" = 0")
    finally:
        run(xt, "release", lease)
    assert (root / "collected/result").read_text() == "worker\n"
    assert not (root / "unexpected-tool").exists()
    assert not (root / "worker/repo.git").exists() and not (worker.parent / "src").exists()
    env["PATH"] = original_path
    (repo / "diagnostics").unlink()
    print("Local run, remote lease and fetch completed without invoking Git or Jujutsu.")

    for directory in (repo, dep):
        git(directory, "init", "-q", "-b", "main")

    def object_bytes(data):
        oid = sha256(data).hexdigest()
        cache = Path(git(kit, "rev-parse", "--absolute-git-dir")) / "lfs/objects" / oid[:2] / oid[2:4] / oid
        cache.parent.mkdir(parents=True, exist_ok=True)
        cache.write_bytes(data)
        (kit / "sample.bin").write_text(f"version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {len(data)}\n")
        return git(repo, "hash-object", "--no-filters", str(cache))

    (dep / "source").write_text("before\n")
    (dep / ".gitattributes").write_text("*.bin filter=lfs -text\n")
    git(dep, "add", "-A")
    git(dep, "commit", "-qm", "initial")
    git(repo, "-c", "protocol.file.allow=always", "submodule", "add", "-q", str(dep), "kit")
    kit = repo / "kit"
    before = object_bytes(os.urandom(8 * 1024 * 1024))
    git(kit, "add", "sample.bin")
    git(kit, "commit", "-qm", "pin")
    git(repo, "add", "-A")
    git(repo, "commit", "-qm", "use kit")
    indexes = [Path(git(directory, "rev-parse", "--absolute-git-dir")) / "index" for directory in (repo, kit)]
    initial = [p.read_bytes() for p in indexes]
    check = "test ! -e kit/.git && cat kit/source && git hash-object --no-filters kit/sample.bin"
    lease = run(xt, "lease", "-t", "box", "--ttl", "2m", "--idle", "1m")
    try:
        (kit / "source").write_text("after\n")
        after = object_bytes(os.urandom(8 * 1024 * 1024))
        original = "before\n" + before
        changed = "after\n" + after
        assert run(xt, "exec", lease, "--", check) == original
        assert run(xt, "exec", lease, "--sync", "--", check) == changed
        assert run(xt, "exec", lease, "--", check) == changed
    finally:
        run(xt, "release", lease)
    assert run(xt, "run", "-t", "box", "--ref", "HEAD", "--", check) == original
    assert initial == [p.read_bytes() for p in indexes]
    assert (worker / "result").read_text() == "worker\n"
    assert run(xt, "run", "-t", "box", *args, "--", "test ! -e kit && cat result") == "worker"
    assert (worker.parent / "src/kit/sample.bin").is_file()
    print("Two 8 MiB objects verified across lease capture, sync, reuse and pinned checkout. Both indexes intact.")

    plain = root / "file input"
    plain.mkdir()
    (plain / "assets").mkdir()
    raw = os.urandom(8 * 1024 * 1024)
    (plain / "assets/data.bin").write_bytes(raw)
    (plain / "assets/.env").write_text("omit this file")
    (plain / "private").write_text("omit this too")
    (plain / "prepare").write_text("#!/bin/sh\ncat assets/data.bin >copy.bin\n")
    (plain / "prepare").chmod(0o755)
    for target in ("here", "box"):
        output = root / ("collected-" + target)
        run(xt, "run", "-t", target, "--files", "assets", "--files", "prepare",
            "--out", output, "--artifact", "result=copy.bin", "--",
            "test ! -e private && test ! -e assets/.env && ./prepare && echo changed >assets/data.bin", cwd=plain)
        assert (output / "artifacts/result/copy.bin").read_bytes() == raw
        assert (plain / "assets/data.bin").read_bytes() == raw
        assert not (plain / "copy.bin").exists() and not (plain / ".git").exists()
    run(xt, "run", "-t", "box", "--files", "prepare", "--",
        "test ! -e assets/data.bin && test ! -e copy.bin && test -x prepare", cwd=plain)
    assert not any(root.glob("xt-files-*")) and not any(root.glob("xt-input-*"))
    print("Selected 8 MiB input verified through local and worker artifacts, warm reuse and cleanup.")
