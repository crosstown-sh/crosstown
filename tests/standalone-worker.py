"""Exercise the worker queue with separate caller state, an SSH
stand-in or a paired loopback worker, and the release supervisor. No configurations or credentials
are inherited from an installed Crosstown client.
"""

import concurrent.futures
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time


ROOT = Path(__file__).resolve().parents[1]
XT = ROOT / "target/standalone-check/release/xt"
CLIENTS = 36
DEVICES = 6
SLOTS = 3


def trial(root, signed):
    worker = root / "worker"
    worker.mkdir()
    policy = f"slots = {SLOTS}\n"
    worker_device = ""
    if signed:
        setup = subprocess.run(["node", ROOT / "tests/worker-roster.mjs", "--fixture", root,
                                str(CLIENTS), str(DEVICES)], check=True, capture_output=True, timeout=10)
        fixture = json.loads(setup.stdout)
        policy += f"""[trust]
state_dir = {json.dumps(str(root / 'worker-state'))}
target = "pool"
allow_agents = true
"""
        worker_device = f"worker_device = {json.dumps(fixture['device'])}"
    (worker / "queue.toml").write_text(policy)
    cfg = root / "targets.toml"
    cfg.write_text(f"""
[targets.pool]
kind = "ssh"
host = "stand-in.invalid"
work_dir = {json.dumps(str(worker))}
ssh = [{json.dumps(str(ROOT / "tests/fake-ssh"))}]
slots = {SLOTS}
worker_queue = true
{worker_device}
""")
    env = dict(HOME=str(root), PATH="/usr/bin:/bin", GIT_CONFIG_NOSYSTEM="1", TMPDIR=str(root))
    if signed:
        # A member probe exchanges only a fingerprint when both sides have
        # the same signed list. The synthetic device has no OS keychain entry.
        member = dict(env, XT_STATE_DIR=str(root / "device-0"), XT_CONFIG=str(cfg))
        probe = subprocess.run([XT, "targets", "--probe", "pool"], cwd=root, env=member,
                               stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=30)
        assert probe.returncode == 0, probe.stderr
        assert json.loads(probe.stdout)["worker_queue"] == {"waiting": 0, "offered": [], "roster_revision": "1"}
    exercise(root, worker, cfg, env, fixture if signed else None, "pool", SLOTS)


def exercise(root, worker, cfg, env, fixture, target, slots):
    signed = fixture is not None
    repo = root / "app"
    repo.mkdir()
    (repo / "run.sh").write_text("""set -eu
# All client homes are separate from this shared slot. A duplicate
# admission at the same slot fails the run, even across callers.
cd "$XT_SLOT_DIR"
mkdir occupied
trap 'rmdir occupied' EXIT
printf '%s %s %s\\n' "$XT_SLOT" "$XT_RUN" "$1"
""")
    for args in (["init", "-q"], ["add", "run.sh"], ["-c", "user.name=trial", "-c",
                 "user.email=trial@example.invalid", "commit", "-qm", "initial"]):
        subprocess.run(["git", *args], cwd=repo, env=env, check=True, timeout=15)

    def client(i, *args):
        state = root / f"device-{i % DEVICES}"
        caller = {"XT_KEY": fixture["keys"][i]} if signed else {"CLAUDECODE": "1"}
        result = subprocess.run(
            [XT, *args], cwd=repo,
            env=dict(env, XT_STATE_DIR=str(state), XT_CONFIG=str(cfg), **caller),
            stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=150
        )
        assert result.returncode == 0, (i, args, result.returncode, result.stderr)
        return result.stdout.strip()

    # Occupy the whole worker through a separate owner until every client
    # has registered. This makes real contention independent of CPU speed.
    leases = []
    outputs = []
    start = time.monotonic()
    with concurrent.futures.ThreadPoolExecutor(max_workers=CLIENTS) as pool:
        try:
            for _ in range(slots):
                leases.append(client(0, "lease", "-t", target, "--ttl", "2m"))
            futures = [pool.submit(client, i, "run", "-t", target, "--timeout", "1m",
                                   "--", "sh", "run.sh", str(i)) for i in range(CLIENTS)]
            end = time.monotonic() + 80
            while True:
                for future in futures:
                    if future.done():
                        raise AssertionError(("early completion", future.result()))
                waiting = json.loads((worker / "run/worker-queue.json").read_text())["waiting"]
                if len(waiting) == CLIENTS:
                    assert all(p["request"]["agent"] and not p["offer"] for p in waiting)
                    if signed:
                        assert len({p["binding"]["signer"] for p in waiting}) == CLIENTS
                    break
                assert time.monotonic() < end, ("registered", len(waiting))
                time.sleep(0.1)
        finally:
            for lease in leases:
                client(0, "release", lease)
        for i, future in enumerate(futures):
            slot, run, ordinal = future.result().split()
            assert int(ordinal) == i
            report = root / f"device-{i % DEVICES}" / "runs" / run / "placement.json"
            candidate = json.loads(report.read_text())["candidates"][target]
            assert candidate["worker_queue"] == {"state": "ready", "slot": int(slot)}
            outputs.append((int(slot), run))
    assert len(set(run for _, run in outputs)) == CLIENTS
    assert {slot for slot, _ in outputs} == set(range(1, slots + 1))
    assert not list(worker.rglob("occupied"))
    ledger = json.loads((worker / "run/worker-queue.json").read_text())
    assert not ledger["waiting"] and not ledger["active"], ledger
    for device in range(DEVICES):
        assert not json.loads(client(device, "leases", "--json"))["leases"]
    label = ("relay" if fixture.get("relay") else "direct") if target == "here" else ("signed" if signed else "trusted SSH")
    print(f"{CLIENTS} {label} callers from {DEVICES} independent states used {slots} shared slots in "
          f"{time.monotonic() - start:.1f}s. No duplicate slot use, waiting tickets or active leases.")


if __name__ == "__main__":
    if "--direct" in sys.argv:
        # The Rust fixture owns the listener and supplies private test keys over stdin.
        fixture = json.load(sys.stdin)
        root = Path(fixture["root"])
        XT = Path(fixture["client"])
        env = dict(HOME=str(root), PATH="/usr/bin:/bin", GIT_CONFIG_NOSYSTEM="1", TMPDIR=str(root))
        exercise(root, root / "worker", root / "targets.toml", env, fixture, "here", 2)
    else:
        with tempfile.TemporaryDirectory(prefix="xt-worker-") as tmp:
            trial(Path(tmp).resolve(), "--signed" in sys.argv)
