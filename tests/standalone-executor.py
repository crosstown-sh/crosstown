"""Run the documented adapter configuration with disposable jobs and no network."""

import json
from pathlib import Path
import os
import re
import subprocess as sp
import sys
import tempfile


TESTS = Path(__file__).resolve().parent
XT = Path(os.environ.get("XT_TEST_BINS", TESTS.parent / "target/standalone-check/release")) / "xt"


def pilot(root, schema):
    repo = root / "repo"
    repo.mkdir()
    config = root / "targets.toml"
    docs = (TESTS.parent / "docs/external-executors.md").read_text()
    sample, = re.findall(r"```toml\n([^`]+)```", docs)
    adapter = [sys.executable, str(TESTS / "fake-executor.py"), str(root)]
    assert sample.count('["/opt/studio/xt-adapter"]') == 1
    # The sibling machine points at a failing adapter. Checking its share
    # of the same allowance must never attempt a provider operation.
    sibling = """
[providers.studio.machine]
account = "demo"
protocol = ["/usr/bin/false"]
[targets.sibling]
provider = "studio"
kind = "external"
work_dir = "/tmp/unused"
included_minutes = 100
max_job_minutes = 96
auto = false
"""
    config.write_text(sample.replace('["/opt/studio/xt-adapter"]', json.dumps(adapter)) + sibling)
    env = dict(PATH="/usr/bin:/bin:/usr/sbin:/sbin", HOME=str(root), XT_CONFIG=str(config),
               XT_STATE_DIR=str(root / "state"), STUDIO_AUTH="fixture-credential")
    if schema:
        (root / "capture").touch()

    def run(*args, expected=0):
        proc = sp.run(args, cwd=repo, env=env, stdin=sp.DEVNULL, capture_output=True, timeout=30)
        assert proc.returncode == expected, (args, proc.stdout, proc.stderr)
        assert b"fixture-credential" not in proc.stdout + proc.stderr
        return proc.stdout

    run("git", "init", "-qb", "main")
    (repo / "input").write_text("first")
    (repo / ".gitignore").write_text("xt-out/\n")
    run("git", "add", ".")
    run("git", "-c", "user.name=test", "-c", "user.email=test@example.invalid",
        "-c", "commit.gpgsign=false", "commit", "-qm", "input")
    (repo / "input").write_text("second")

    def latest():
        return json.loads(run(XT, "ps", "--all", "--json"))["runs"][0]["id"]

    base = [XT, "run", "-t", "batch", "--need", "pool=west", "--need", "sdk>=16.2", "--ref", "HEAD"]
    out = run(*base, "--secret", "PACKAGE_KEY", "--fetch", "out.txt", "--artifact", "saved=data.bin", "--junit", "result.xml", "--",
              """test "${#PACKAGE_KEY}" = 13 || exit 99
cat input >out.txt
printf 'ab\\000cd' >data.bin
echo '<testsuite name="trial"><testcase name="job"/></testsuite>' >result.xml
printf 'done\\000'
exit 17""", expected=17)
    assert out == b"done\0"
    job = latest()
    signed = run(XT, "record", job)
    (root / "record.json").write_bytes(signed)
    run(XT, "verify", root / "record.json")
    record = json.loads(signed)["record"]
    assert record["provider"]["egress"] == ["packages.example"]
    assert record["provider"]["egress_confirmed"] is True
    assert record["provider"]["provider_secrets"] == ["PACKAGE_KEY"]
    assert record["provider"]["provider_secrets_confirmed"] is True
    assert b"synthetic-key" not in signed
    assert record["provider"]["executor"]["lease"] == job
    assert record["provider"]["executor"]["offer_index"] == 1
    assert record["provider"]["unavailable_offers"] == [0]
    assert record["provider"]["output"]["exit"] == record["exit"] == 17
    assert record["results"]["summary"]["tests"] == 1
    assert record["charge"]["billed_minutes"] == 2
    output = repo / "xt-out" / job
    assert (output / "fetched/out.txt").read_text() == "first"
    assert (output / "artifacts/saved/data.bin").read_bytes() == b"ab\0cd"
    assert (repo / "input").read_text() == "second"

    targets = json.loads(run(XT, "targets", "--json"))["targets"]
    assert {t["capabilities"]["trust"] for t in targets} == {"rented", "third_party"}
    batch = next(t for t in targets if t["name"] == "batch")
    assert batch["egress"] == ["packages.example"] and batch["minimum_runtime"] == "container"
    assert "egress_control" in batch["capabilities"]["features"]
    assert "provider_secrets" in batch["capabilities"]["features"]
    assert batch["provider_secrets"] == {"allowed":["PACKAGE_KEY"],"defaults":[]}
    assert "offline" not in batch["capabilities"]["features"]
    assert all(t["provider"] == "studio" and "pool=west" in t["tags"] for t in targets)
    left = [XT, "left", "sibling"]
    run(*left)
    mode = root / "mode"
    mode.write_text("public")
    run(*base, "--", "true", expected=125)
    assert (root / "calls").read_text().splitlines().count("submit") == 1
    mode.write_text("lost-submit")
    run(*base, "--", "true", expected=125)
    lost = latest()
    assert len(json.loads(run(XT, "usage", "--json"))["pending"]) == 1
    assert b"5 of them held" in run(*left, expected=1)
    run(XT, "reconcile", lost, expected=1)
    run(XT, "sweep", "batch", expected=1)
    mode.write_text("")
    run(XT, "cancel", lost)
    run(*left)

    mode.write_text("running")
    run(*base, "--timeout", "4s", "--", "true", expected=124)
    run(*left, expected=2)
    calls = (root / "calls").read_text().splitlines()
    assert calls.count("submit") == calls.count("release") == 3
    assert calls.count("cancel") == calls.count("collect") == 1
    assert not json.loads(run(XT, "usage", "--json"))["pending"]
    assert not json.loads((root / "inventory.json").read_text())
    assert not list((root / "state/runs").glob("*/executor-transfer"))
    print("Executor verified with ordered fallback, snapshot, reports, lost submission and timeout")
    if schema:
        sp.run(["node", TESTS / "standalone-executor.mjs", root / "wire.jsonl"], check=True)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        pilot(Path(directory).resolve(), "--schema" in sys.argv)
