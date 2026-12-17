"""Exercise a local, already running Docker engine using a cached Linux image.
No pulls or port mappings. Only per-run containers with networking disabled.
"""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess as sp
import tempfile
import time

project = Path(__file__).resolve().parents[1]
xt = Path(os.environ.get("XT_TEST_BINS", project / "target/standalone-check/release")).resolve() / "xt"
image = os.environ["XT_TEST_CONTAINER_IMAGE"]
assert re.fullmatch(r"sha256:[a-f0-9]{64}", image)
client = shutil.which("docker")
socket = os.environ["XT_TEST_CONTAINER_SOCKET"]
assert client and Path(socket).is_socket()

with tempfile.TemporaryDirectory(prefix="xt-container-") as tmp:
    root = Path(tmp).resolve()
    repo = root / "repo"
    cwd = repo / "sub"
    cwd.mkdir(parents=True)
    state = root / "state"
    config = root / "targets.toml"
    examples = project / "examples/container"
    provider = root / "provider.toml"
    target = root / "target.toml"
    provider.write_text((examples / "provider.toml").read_text()
                        .replace('"/usr/bin/docker"', json.dumps(client))
                        .replace('"/var/run/docker.sock"', json.dumps(socket)))
    target.write_text((examples / "target.toml").read_text().replace("sha256:" + "0"*64, image)
                      + """setup = 'echo READY=ok > "$XT_ENV"'\n""")
    worker = os.getenv("XT_TEST_WORKER") == "1"
    host = root / "worker"
    if worker:
        host.mkdir(mode=0o700)
        (host / "container.toml").write_text((examples / "worker.toml").read_text()
            .replace("sha256:" + "0"*64, image)
            .replace('"/usr/bin/docker"', json.dumps(client))
            .replace('"/var/run/docker.sock"', json.dumps(socket)))
        (host / "queue.toml").write_text("slots = 1\n")
        target.write_text((examples / "ssh.toml").read_text().replace("sha256:" + "0"*64, image)
            .replace('"/home/builder/xt"', json.dumps(str(host)))
            + 'worker_queue = true\nssh = [' + json.dumps(str(project / "tests/fake-ssh")) + ']\n'
            + """setup = 'echo READY=ok > "$XT_ENV"'\n""")
    manifest = os.getenv("XT_TEST_MANIFEST")
    if manifest:
        assert re.fullmatch(r"sha256:[a-f0-9]{64}", manifest)
        # Use a pull-refusing client even if the cached image disappears during the trial.
        import shlex
        wrapper = root / "offline"
        wrapper.write_text('#!/bin/sh\nif [ "$3" = image ] && [ "$4" = pull ]; then exit 90; fi\nexec ' + shlex.quote(client) + ' "$@"\n')
        wrapper.chmod(0o700)
        arch = sp.check_output([client,"--host","unix://" + socket,"image","inspect","--format","{{.Architecture}}",image],
                               env=dict(PATH="/usr/bin:/bin",HOME=str(root)),timeout=10,text=True).strip()
        assert re.fullmatch(r"[a-z0-9_]+",arch)
        if arch == "amd64":
            arch = "x64"
        policy = host / "container.toml" if worker else provider
        prefix = "engine" if worker else "container"
        policy.write_text(policy.read_text().replace(json.dumps(client), json.dumps(str(wrapper))) +
            f'\n[[{prefix}.sources]]\nrepository="registry.example/test/fixture"\narch="{arch}"\nmanifest="{manifest}"\nimage="{image}"\n')
        target.write_text(target.read_text() + f'image_manifest="{manifest}"\n')
    env = dict(HOME=str(root), XT_STATE_DIR=str(state), XT_CONFIG=str(config),
               PATH="/usr/bin:/bin", GIT_CONFIG_NOSYSTEM="1", HELLO="two ' words", PRIVATE="no",
               DOCKER_HOST="tcp://invalid.invalid:1", DOCKER_CONTEXT="unwanted")

    def call(*args, expected=0):
        p = sp.run(args, env=env if args[0] != client else dict(PATH="/usr/bin:/bin", HOME=str(root)), cwd=cwd, capture_output=True, stdin=sp.DEVNULL, timeout=60)
        assert p.returncode == expected, (args, p.returncode, p.stdout, p.stderr)
        return p.stdout

    def sandbox(run_dir):
        return (host / "run" / ("guest-1-" + run_dir.name) if worker else run_dir) / "sandbox"

    def check_removed():
        if worker:
            assert not list((host / "run").glob("guest-*"))
            assert not list((host / "run").glob("*.zip"))
            assert not (host / "repo/s1/src").exists()
            return
        for path in (state / "runs").glob("*/remote.json"):
            r = json.loads(path.read_text())
            assert r["confirmed"] and r["removed"] and r["offline"] and r["image"] == image, r
            assert not (path.parent / "sandbox").exists()
            assert not call(client, "--host", "unix://" + socket, "container", "ls", "-a", "--no-trunc",
                            "--filter", "id=" + r["id"], "--format", "{{.ID}}").strip()

    call("git", "init", "-q", "-b", "main", str(repo))
    (repo / "top").write_text("top")
    (cwd / "input").write_text("first")
    call("git", "add", "-A")
    call("git", "-c", "user.name=fixture", "-c", "user.email=fixture@example.invalid", "commit", "-qm", "work")
    (cwd / "input").write_text("second")
    add = [xt, "add", "box", "--from", target, "--provider-from", provider, "--json"]
    if worker:
        add = [xt, "add", "box", "--from", target, "--json"]
    preview = json.loads(call(*add, "--dry-run"))
    assert preview["targets"][0]["container_image"] == image
    assert preview["targets"][0]["egress"] == [] and not preview["targets"][0]["auto"]
    assert not config.exists()
    assert json.loads(call(*add))["written"]
    doctor = call(xt, "doctor")
    if manifest:
        assert preview["targets"][0]["image_manifest"] == manifest
        assert json.loads(call(xt, "targets", "--probe", "box"))["image_cached"]
        assert b"verified" in doctor
    else:
        assert b"image verified" in doctor
    base = [xt, "run", "-t", "box", "--need", "cap:offline", "--need", "runtime:container"]
    cmd = r"""set -eu
test "$(cat input)" = second
test "$(cat ../top)" = top
test "$READY" = ok
printf '%s' "$HELLO" > passed
test -z "${PRIVATE:-}"
test -z "${DOCKER_HOST:-}"
test ! -e /var/run/docker.sock
test ! -e /sys/class/net/eth0
test "$(id -u)" != 0
test ! -w /etc
printf changed > input
printf 'output\000bytes' > result
echo '<testsuite name="trial"><testcase name="job"/></testsuite>' > tests.xml
printf 'done\000ok'
exit 17"""
    out = root / "output"
    assert call(*base, "--env", "HELLO", "--fetch", "result", "--fetch", "passed", "--out", out, "--junit", "tests.xml",
                "--artifact", "bundle=result", "--", cmd, expected=17) == b"done\0ok"
    assert (cwd / "input").read_text() == "second" and not (cwd / "result").exists()
    assert (out / "fetched/passed").read_text() == env["HELLO"]
    assert (out / "fetched/result").read_bytes() == (out / "artifacts/bundle/result").read_bytes() == b"output\0bytes"
    run = next((state / "runs").iterdir()).name
    signed = call(xt, "record", run)
    (root / "signed.json").write_bytes(signed)
    call(xt, "verify", root / "signed.json")
    record = json.loads(signed)["record"]
    if manifest:
        assert record["usage"]["image_pulled"] is False and record["usage"]["image_manifest"] == manifest
        assert b"registry.example" not in signed
    receipt = record["usage" if worker else "provider"]
    assert receipt["image"] == image and receipt["exit"] == 17 and receipt["offline"] and receipt["removed"]
    assert record["execution"]["runtime"] == "container" and record["results"]["summary"]["tests"] == 1
    assert b"two ' words" not in signed and socket.encode() not in signed
    if os.getenv("XT_TEST_CGROUP") or (record["usage"] or {}).get("peak_bytes"):
        assert record["usage"]["peak_bytes"] > 0 and record["usage"]["cpu_us"] > 0, record["usage"]
        assert record["usage"]["image"] == image and record["usage"]["containment"] == "container"
        print("Guest measurement:", record["usage"]["peak_bytes"], "bytes and", record["usage"]["cpu_us"], "CPU µs", flush=True)
    check_removed()
    print("Offline engine, snapshot isolation, streams, setup, signed exit, reports and files verified.", flush=True)

    assert call(*base, "--ref", "HEAD", "--", "cat input") == b"first"
    assert call(*base, "--files", "input", "--", "test ! -e ../top && cat input") == b"second"
    assert call(*base, "--no-source", "--", "test ! -e input && test ! -e .git && echo clean") == b"clean\n"
    if (record["usage"] or {}).get("peak_bytes"):
        # Replay only the explicitly requested sample command to check
        # what the next admission sees, with independent job IDs.
        previous = None
        for _ in range(2):
            seen = set((state / "runs").iterdir())
            call(*base, "--no-source", "--", "echo sample")
            current, = set((state / "runs").iterdir()) - seen
            item = json.loads(call(xt, "record", current.name))["record"]
            if previous is not None:
                assert item["placement"]["candidates"]["box"]["learned_peak_bytes"] == previous
            previous = item["usage"]["peak_bytes"]
            assert previous > 0
        print("Fresh admission reused the guest peak for the same command and image.", flush=True)
    call(*base, "--no-source", "--timeout", "4s", "--", "sleep 60", expected=124)
    check_removed()
    print("Ref, selected files, no-source and timeout verified.", flush=True)

    for orphan in [False, True]:
        before = set((state / "runs").iterdir())
        p = sp.Popen([*base, "--no-source", "--", "echo started > alive; sleep 60"], cwd=cwd, env=env,
                     stdin=sp.DEVNULL, stdout=sp.PIPE, stderr=sp.PIPE)
        try:
            for _ in range(400):
                fresh = set((state / "runs").iterdir()) - before
                if fresh and (sandbox(next(iter(fresh))) / "src/alive").exists():
                    break
                if p.poll() is not None:
                    raise AssertionError(p.communicate())
                time.sleep(.05)
            else:
                raise AssertionError("container never started")
            run_dir, = fresh
            if orphan:
                p.kill()
            else:
                call(xt, "cancel", run_dir.name)
            p.wait(timeout=20)
            assert p.returncode == (-9 if orphan else 130), p.communicate()
            for _ in range(300):
                if not sandbox(run_dir).exists():
                    break
                time.sleep(.05)
            if orphan:
                call(xt, "cancel", run_dir.name)
            check_removed()
        finally:
            if p.poll() is None:
                p.kill()
                p.wait()
    print("Cancellation and client death removed only the owned containers.", flush=True)
