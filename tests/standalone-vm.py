"""Opt-in hardware trial for a trusted local Linux image. Each run boots QEMU."""
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import selectors
import shutil
import subprocess as sp
import tempfile
import time


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def main():
    if not __debug__ or os.environ.get("XT_TEST_KVM") != "1":
        raise SystemExit("Read docs/virtual-machines.md and explicitly opt in with XT_TEST_KVM=1")
    assert platform.system() == "Linux" and platform.machine() == "x86_64"
    worker = os.environ.get("XT_TEST_WORKER") == "1"
    project = Path(__file__).resolve().parents[1]
    xt = Path(os.environ.get("XT_TEST_BINS", project / "target/standalone-check/release")).resolve() / "xt"
    disk = Path(os.environ["XT_TEST_VM_DISK"]).absolute()
    expected = os.environ["XT_TEST_VM_SHA256"]
    assert re.fullmatch("[0-9a-f]{64}", expected)
    assert disk.is_file() and not disk.is_symlink() and digest(disk) == expected
    client = Path(shutil.which("qemu-system-x86_64")).resolve()
    assert os.access("/dev/kvm", os.R_OK | os.W_OK)
    examples = project / "examples/vm"
    with tempfile.TemporaryDirectory(prefix="xt-kvm-") as tmp:
        root = Path(tmp).resolve()
        assert shutil.disk_usage(root).free > disk.stat().st_size + (1 << 30)
        repo = root / "source"
        cwd = repo / "sub"
        cwd.mkdir(parents=True)
        state = root / "state"
        cfg = root / "targets.toml"
        provider, target = root / "provider.toml", root / "target.toml"
        provider.write_text((examples / provider.name).read_text()
                            .replace('"/usr/bin/qemu-system-x86_64"', json.dumps(str(client)))
                            .replace('"/srv/crosstown/linux.raw"', json.dumps(str(disk)))
                            .replace("8589934592", str(disk.stat().st_size)).replace("0"*64, expected))
        target.write_text((examples / target.name).read_text().replace("0"*64, expected) +
                          """setup = 'echo READY=ok > "$XT_ENV"'\n""")
        env = dict(PATH="/usr/bin:/bin:/usr/local/bin", HOME=str(root), XT_CONFIG=str(cfg),
                   XT_STATE_DIR=str(state), PRIVATE="keep-out", HELLO="two ' words", GIT_CONFIG_NOSYSTEM="1")

        def call(*args, code=0):
            p = sp.run(args, env=env, cwd=cwd, stdin=sp.DEVNULL, capture_output=True, timeout=360)
            assert p.returncode == code, (args, p.returncode, p.stdout, p.stderr)
            return p.stdout

        call("git", "init", "-q", "--template=")
        (cwd / "input").write_text("clean")
        call("git", "add", "input")
        call("git", "-c", "user.name=Fixture", "-c", "user.email=test@example.org", "commit", "-qm", "work")
        (cwd / "input").write_text("dirty")
        (cwd / "other").write_text("private")
        add = [xt, "add", "guest", "--from", target, "--json"]
        if worker:
            assert os.geteuid() != 0
            work = root / "worker"
            work.mkdir(mode=0o700)
            (work / "queue.toml").write_text("slots=1\nminimum_runtime='vm'\n")
            policy = work / "vm.toml"
            policy.write_bytes(provider.read_bytes())
            policy.chmod(0o600)
            fake = project / "tests/fake-ssh"
            assert os.access(fake, os.X_OK)
            target.write_text((examples / "worker.toml").read_text()
                              .replace('"/srv/crosstown-trial"', json.dumps(str(work)))
                              .replace("0"*64, expected) + f"ssh = [{json.dumps(str(fake))}]\n" +
                              """setup = 'echo READY=ok > "$XT_ENV"'\n""")
        else:
            add.extend(["--provider-from", provider])
        preview = json.loads(call(*add, "--dry-run"))["targets"][0]
        image = preview["worker_vm_image"] if worker else preview["vm_image"]["id"]
        assert image == "sha256:" + expected
        assert not cfg.exists() and json.loads(call(*add))["written"]
        reading = json.loads(call(xt, "targets", "--probe", "guest"))
        assert reading["image_cached"]
        if worker:
            assert reading["worker_queue"]["minimum_runtime"] == "vm"
            assert reading["vm_image"]["id"] == image
            assert str(disk) not in json.dumps(reading)
        else:
            assert b"image verified" in call(xt, "doctor")
        base = [xt, "run", "-t", "guest", "--need", "runtime:vm", "--need", "cap:offline", "--timeout", "5m"]
        out = root / "output"
        check = r"""set -eu
test "$(cat input)" = dirty
test "$READY" = ok
test -z "${PRIVATE:-}"
test "$(ls /sys/class/net)" = lo
test ! -e /tmp/previous-run
touch /tmp/previous-run
printf '%s' "$HELLO" > passed
printf 'output\000bytes' > result
printf '<testsuite><testcase name="one"/></testsuite>' > report.xml
printf 'done\000ok'
exit 17"""
        assert call(*base, "--env", "HELLO", "--fetch", "passed", "--out", out, "--junit", "report.xml",
                    "--artifact", "bundle=result", "--", check, code=17) == b"done\0ok"
        assert (out / "artifacts/bundle/result").read_bytes() == b"output\0bytes"
        assert (out / "fetched/passed").read_text() == env["HELLO"]
        assert not (cwd / "result").exists()
        run, = (state / "runs").iterdir()
        signed = root / "record.json"
        signed.write_bytes(call(xt, "record", run.name))
        call(xt, "verify", signed)
        record = json.loads(signed.read_bytes())["record"]
        assert record["execution"]["runtime"] == "vm"
        receipt = record["usage" if worker else "provider"]
        assert receipt["removed"] and receipt["image"] == image
        if worker:
            assert receipt["vm_image"] == reading["vm_image"] and receipt["offline"]
            assert not (work / "source/s1/src").exists()
        assert record["results"]["summary"]["tests"] == 1
        assert call(*base, "--files", "input", "--", "test ! -e other && cat input") == b"dirty"
        call(*base, "--no-source", "--", 'test -z "$(ls -A)" && test ! -e /tmp/previous-run')
        print("Guest source, files, reports, signed record and disposable disk OK", flush=True)

        for abrupt in (False, True):
            before = set((state / "runs").iterdir())
            p = sp.Popen([*base, "--no-source", "--", "echo alive; sleep 180"], cwd=cwd, env=env,
                         stdin=sp.DEVNULL, stdout=sp.PIPE, stderr=sp.DEVNULL)
            try:
                with selectors.DefaultSelector() as selector:
                    selector.register(p.stdout, selectors.EVENT_READ)
                    assert selector.select(300) and p.stdout.readline() == b"alive\n"
                run, = set((state / "runs").iterdir()) - before
                # Only inspect this client's descendants, including a worker via fake SSH.
                def descendants(pid):
                    for path in Path(f"/proc/{pid}/task").glob("*/children"):
                        try:
                            children = path.read_text().split()
                        except FileNotFoundError:
                            continue
                        for child in children:
                            yield Path("/proc") / child
                            yield from descendants(child)
                guest, = [proc for proc in descendants(p.pid) if (proc / "exe").resolve() == client]
                if abrupt:
                    p.kill()
                else:
                    call(xt, "cancel", run.name)
                assert p.wait(timeout=20) == (-9 if abrupt else 130)
                for _ in range(200):
                    if not (guest / "exe").exists():
                        break
                    time.sleep(.05)
                assert not (guest / "exe").exists()
                if abrupt:
                    call(xt, "sweep", "guest")
                assert json.loads((run / "meta.json").read_bytes())["state"] == "cancelled"
            finally:
                if p.poll() is None:
                    p.kill()
                    p.wait()
        assert digest(disk) == expected
        print("Cancellation, client loss and immutable base verified")


if __name__ == "__main__":
    main()
