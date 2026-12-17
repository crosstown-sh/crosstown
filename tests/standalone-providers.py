"""Exercise the isolated release with two local machine adapters and fake SSH."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


TESTS = Path(__file__).resolve().parent
XT = Path(os.environ.get("XT_TEST_BINS", TESTS.parent / "target/standalone-check/release")).resolve() / "xt"


def pilot(root, cli, watchdog):
    repo = root / "repo"
    repo.mkdir()
    env = dict(
        PATH="/usr/bin:/bin:/usr/sbin:/sbin",
        HOME=str(root),
        XT_CONFIG=str(root / "targets.toml"),
        XT_STATE_DIR=str(root / "state"),
        STUDIO_TOKEN="trial-isolated-credential",
    )

    def run(*args, expected=0):
        result = subprocess.run(args, cwd=repo, env=env, capture_output=True,
                                stdin=subprocess.DEVNULL, timeout=30, text=True)
        assert result.returncode == expected, (args, result.stdout, result.stderr)
        return result.stdout

    run("git", "init", "-qb", "main")
    (repo / "input").write_text("hello")
    run("git", "add", "input")
    run("git", "-c", "user.name=test", "-c", "user.email=test@example.invalid",
        "-c", "commit.gpgsign=false", "commit", "-qm", "input")

    command = [sys.executable, str(TESTS / "fake-machine.py"), str(root)]
    key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINdamAGCsQq31Uv+08lkBzoO4XLz2qYjJa8CGmj3B1Ea"
    endpoint = {"sshPort": 3222, "hostKeys": [key]} if cli else {"port": 3222, "host_keys": [key]}
    (root / "endpoint.json").write_text(json.dumps(endpoint))
    adapter = f"protocol = {json.dumps(command)}"
    if cli:
        create = command + ["create", "{account}", "{name}", "{lease}", "{expires_at}", "{offer.size}"]
        listing = command + ["list", "{account}", "{offer.size}"]
        delete = command + ["delete", "{account}", "{id}"]
        adapter = f"""
[providers.studio.machine.cli]
create = {json.dumps(create)}
list = {json.dumps(listing)}
delete = {json.dumps(delete)}
available = "/can_create"
items = "/machines"
created = "/machine"
lease = "/lease"
account = "/account"
name = "/name"
id = "/id"
address = "/address"
port = "/sshPort"
host_keys = "/hostKeys"
"""
    Path(env["XT_CONFIG"]).write_text(f"""
[providers.studio]
tags = ["pool=west", "render"]

[providers.studio.machine]
account = "test"
env = ["STUDIO_TOKEN"]
pinned_ssh = true
{adapter}

[targets.render]
kind = "external"
provider = "studio"
offer.size = "full"
fallback_offers = [{{ size = "large; echo $(false)" }}, {{ size = "spare" }}]
tags = ["sdk=16.10"]
user = "builder"
work_dir = {json.dumps(str(root / "host"))}
ssh = [{json.dumps(str(TESTS / "fake-ssh"))}]
auto = false
max_job_minutes = 30
included_minutes = 120
""")

    assert "provider list verified" in run(XT, "doctor")
    assert "fits" in run(XT, "left", "render", "--timeout", "5m")
    row, = json.loads(run(XT, "targets", "--json"))["targets"]
    assert "pinned_ssh" in row["capabilities"]["features"]
    assert row["included_only"] and row["provider_tags"] == ["pool=west", "render"]
    assert (root / "calls").read_text().splitlines() == ["list"] * 3
    result = run(XT, "run", "-t", "render", "--paid", "never", "--timeout", "5m",
                 "--need", "cap:pinned_ssh", "--need", "render", "--need", "sdk>=16.2", "--fetch", "output",
                 "--out", root / "fetched", "--", 'test -z "$STUDIO_TOKEN" && cp input output && echo ok')
    assert result.strip() == "ok" and (root / "fetched/output").read_text() == "hello"
    assert not json.loads((root / "resources.json").read_text())
    run(XT, "sweep", "render")
    usage = json.loads(run(XT, "usage", "--json"))
    assert not usage["pending"]
    job, = (root / "state/runs").iterdir()
    record = run(XT, "record", job.name)
    assert env["STUDIO_TOKEN"] not in record
    receipt = json.loads(record)["record"]["provider"]
    assert receipt["machine"]["lease"] == job.name
    assert receipt["ssh"]["port"] == 3222 and key not in record
    fingerprint, = receipt["ssh"]["allowed_fingerprints"]
    assert fingerprint.startswith("SHA256:")
    assert receipt["unavailable_offers"] == [0] and receipt["machine"]["offer_index"] == 1
    (root / "record.json").write_text(record)
    run(XT, "verify", root / "record.json")

    def simulate(mode, expected_ops):
        (root / "fault").write_text(mode)
        before = set((root / "state/runs").iterdir())
        offset = len((root / "calls").read_text().splitlines())
        run(XT, "run", "-t", "render", "--", "echo unexpected", expected=125)
        assert (root / "calls").read_text().splitlines()[offset:] == expected_ops
        created, = set((root / "state/runs").iterdir()) - before
        return created.name

    simulate("uncertain", ["list"])
    simulate("sold-out", ["list"] * 3)
    assert not json.loads(run(XT, "usage", "--json"))["pending"]
    unresolved = simulate("lost-create", ["list", "list", "create" if cli else "acquire"])
    assert len(json.loads(run(XT, "usage", "--json"))["pending"]) == 1
    assert len(json.loads((root / "resources.json").read_text())) == 1
    run(XT, "cancel", unresolved)
    assert not json.loads((root / "resources.json").read_text())
    assert not json.loads(run(XT, "usage", "--json"))["pending"]
    print("CLI" if cli else "JSON", "fallback, SSH, fetch, signature, refusals and lost-create cleanup verified")

    if not watchdog:
        return
    (root / "capture-wire").touch()
    guard = root / "guard"
    guard.mkdir(mode=0o700)
    daemon = XT.with_name("xtd")
    cfg = Path(env["XT_CONFIG"])
    config = cfg.read_text().replace(
        'account = "test"',
        f'account = "test"\nwatchdog = {{ xtd = "{daemon}", socket = "{guard}/beat" }}',
    ).replace("max_job_minutes = 30", 'max_job_minutes = 30\nlease_ttl = "6s"\nuptime_max = "1h"')
    if cli:
        config = config.replace('"{offer.size}"]\nlist =', '"{offer.size}", "{watchdog}"]\nlist =')
    cfg.write_text(config)
    (root / "fault").write_text("")
    row, = json.loads(run(XT, "targets", "--json"))["targets"]
    assert "watchdog" in row["capabilities"]["features"]
    client = subprocess.Popen(
        [XT, "run", "-t", "render", "--paid", "never", "--need", "cap:watchdog",
         "--timeout", "30s", "--", "sleep 4 && echo guarded"],
        cwd=repo, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        stdin=subprocess.DEVNULL, text=True)
    service = None
    try:
        boot = root / "boot.json"
        end = time.monotonic() + 12
        while not boot.exists() and client.poll() is None and time.monotonic() < end:
            time.sleep(.05)
        assert boot.exists(), "provider did not supply a boot policy"
        assert env["STUDIO_TOKEN"] not in boot.read_text()
        service = subprocess.Popen([daemon, "1", "watchdog", boot], cwd=root, env={"PATH": env["PATH"]},
                                   stdin=subprocess.DEVNULL)
        state = guard / "watchdog-state.json"
        end = time.monotonic() + 12
        first = None
        while client.poll() is None and time.monotonic() < end:
            if state.exists():
                first = json.loads(state.read_text())["last"]
                if first is not None:
                    break
            time.sleep(.05)
        out, error = client.communicate(timeout=30)
        assert client.returncode == 0 and out.strip() == "guarded", (out, error)
        assert first and json.loads(state.read_text())["last"] > first
        assert service.poll() is None and not (root / "stops").exists()
        assert not json.loads((root / "resources.json").read_text())
        assert not json.loads(run(XT, "usage", "--json"))["pending"]
        if "--schema" in sys.argv and not cli:
            # The machine is already gone. Confirm a late idempotent stop too.
            (guard / "budget-until").write_text("0")
            assert service.wait(timeout=8) == 0
            subprocess.run(["node", TESTS / "standalone-protocol.mjs", root], check=True, timeout=20)
    finally:
        # The fixture has no actual machine to tear down with the service on it.
        for process in (service, client):
            if process is not None and process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
    print("CLI" if cli else "JSON", "watchdog boot, signed renewal and normal release verified")


if __name__ == "__main__":
    for declarative in (False, True):
        with tempfile.TemporaryDirectory(prefix="xt-provider-") as work:
            pilot(Path(work).resolve(), declarative, bool({"--watchdog", "--schema"} & set(sys.argv[1:])))
