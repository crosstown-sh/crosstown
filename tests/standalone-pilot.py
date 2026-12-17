"""Exercise release shims and real offline Cargo in a disposable workspace."""

import json
import hashlib
import os
from pathlib import Path
import subprocess
import tempfile
import time


ROOT = Path(__file__).resolve().parents[1]
CLIENT = ROOT / "target/standalone-check/release/xt"


def pilot(work):
    state = work / "state"
    config = work / "targets.toml"
    body = work / "box.toml"
    body.write_text(f"""kind = "ssh"
host = "example.invalid"
work_dir = {json.dumps(str(work / "host"))}
ssh = [{json.dumps(str(ROOT / "tests/fake-ssh"))}]
slots = 2
""")
    intercept = """
[intercept]
move = true
targets = ["box"]
move_after = "0s"
fetch = {build = ["target/debug/xt-trial"]}
"""
    project = work / "project"
    (project / "src").mkdir(parents=True)
    (project / "Cargo.toml").write_text(
        '[package]\nname = "xt-trial"\nversion = "0.0.0"\nedition = "2021"\n'
    )
    source = project / "src/main.rs"
    source.write_text('fn main() { println!("committed"); }\n')
    (project / ".gitignore").write_text("/target\n")

    env = {k: os.environ[k] for k in ("PATH", "HOME", "TMPDIR", "RUSTUP_HOME", "CARGO_HOME") if k in os.environ}
    env.update(XT_CONFIG=str(config), XT_STATE_DIR=str(state), CARGO_NET_OFFLINE="true")

    def run(*args, keys=None):
        result = subprocess.run(
            args, cwd=project, env=env, input=keys, stdin=subprocess.DEVNULL if keys is None else None,
            capture_output=True, text=True, timeout=60
        )
        if result.returncode:
            raise RuntimeError(f"{args} exited {result.returncode}\n{result.stdout}\n{result.stderr}")
        return result

    local = (CLIENT, "add", "here", "--local", "--slots", "2", "--json")
    preview = json.loads(run(*local, "--dry-run").stdout)
    assert not preview["written"] and not config.exists()
    assert json.loads(run(*local).stdout)["targets"] == preview["targets"]
    remote = json.loads(run(CLIENT, "add", "box", "--from", body, "--tag", "build-pool", "--json").stdout)
    assert "build-pool" in remote["targets"][0]["tags"] and not remote["targets"][0]["auto"]
    aliases = work / "aliases"
    aliases.write_text("Host test-only *.invalid\n")
    imported = json.loads(run(CLIENT, "import", "--ssh-config", aliases, "--json").stdout)
    assert imported["candidates"] == {"test-only": "test-only"}
    with config.open("a") as f:
        f.write(intercept)
    print("Created isolated local and simulated SSH targets and previewed SSH aliases.")

    run("git", "init", "-q")
    run("git", "add", ".")
    run("git", "-c", "user.name=test", "-c", "user.email=test@example.invalid",
        "-c", "commit.gpgsign=false", "commit", "-qm", "sample")
    source.write_text(
        'fn main() { println!("changed"); }\n'
        '#[test] fn isolated() { assert_eq!(42, 40 + 2); }\n'
    )
    run(CLIENT, "setup", "shims")
    env["PATH"] = str(state / "shims") + os.pathsep + env["PATH"]
    run(CLIENT, "hold", "here")
    try:
        for mode in ("test", "build"):
            result = run("cargo", mode, "--offline", "-j", "1")
            assert "xt: running on box" in result.stderr, result.stderr
            if mode == "test":
                assert "1 passed" in result.stdout and not (project / "target").exists()
            print(result.stderr.splitlines()[0])

        binary = project / "target/debug/xt-trial"
        assert [p for p in (project / "target").rglob("*") if p.is_file()] == [binary]
        assert run(binary).stdout == "changed\n"
        print("Only the requested binary returned. It includes the uncommitted edit.")
        run(CLIENT, "release", "here")
        result = run("cargo", "test", "--offline", "-j", "1")
        assert "xt: running on here" in result.stderr and "1 passed" in result.stdout
        print(result.stderr.splitlines()[0])

        lease = run(CLIENT, "lease", "-t", "here", "--ttl", "2m").stdout.strip()
        try:
            first = run(CLIENT, "exec", lease, "--", "cargo", "test", "--offline", "-j", "1")
            assert "1 passed" in first.stdout
            source.write_text(source.read_text().replace("changed", "leased"))
            second = run(CLIENT, "exec", lease, "--sync", "--", "cargo", "run", "--offline", "-j", "1")
            assert second.stdout == "leased\n"
            rows = json.loads(run(CLIENT, "ps", "--all", "--json").stdout)["runs"]
            commands = [r for r in rows if r.get("lease") == lease]
            assert len(commands) == 2 and commands[0]["slot"] == commands[1]["slot"]
            print("Two Cargo commands reused the same slot and saw the edit.")
        finally:
            run(CLIENT, "release", lease)

        lease = run(CLIENT, "lease", "-t", "box", "--ttl", "2m").stdout.strip()
        try:
            first = run(CLIENT, "exec", lease, "--",
                        "touch remote-only && cargo run --offline -j 1")
            assert first.stdout == "leased\n"
            assert not (project / "remote-only").exists()
            source.write_text(source.read_text().replace("leased", "updated"))
            pinned = run(CLIENT, "exec", lease, "--",
                         "test -f remote-only && cargo run --offline -j 1")
            assert pinned.stdout == "leased\n"
            synced = run(CLIENT, "exec", lease, "--sync", "--",
                         "test ! -e remote-only && cargo run --offline -j 1")
            assert synced.stdout == "updated\n"
            print("SSH kept the remote edit and first source until an explicit sync rebuilt the program.")
        finally:
            run(CLIENT, "release", lease)

        watcher = subprocess.Popen(
            [CLIENT, "watch", "-t", "box", "--ttl", "90s", "--", "cargo", "run", "--offline", "-j", "1"],
            cwd=project, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
        )

        def watch_runs(count):
            until = time.monotonic() + 35
            while time.monotonic() < until:
                if watcher.poll() is not None:
                    raise RuntimeError(watcher.communicate())
                current = json.loads(run(CLIENT, "leases", "--json").stdout)["leases"]
                if len(current) == 1 and current[0]["state"] == "ready":
                    lease_id = current[0]["id"]
                    rows = json.loads(run(CLIENT, "ps", "--all", "--json").stdout)["runs"]
                    runs = [r for r in rows if r.get("lease") == lease_id and r["exit"] == 0]
                    if len(runs) == count:
                        return lease_id
                time.sleep(0.1)
            raise RuntimeError(f"watch did not complete {count} invocations")

        try:
            watching = watch_runs(1)
            source.write_text(source.read_text().replace("updated", "watched"))
            assert watch_runs(2) == watching
            run(CLIENT, "release", watching)
            stdout, stderr = watcher.communicate(timeout=15)
            assert watcher.returncode == 0 and stdout == "updated\nwatched\n", (stdout, stderr)
            print("An edit triggered a second Cargo run on the same SSH lease.")
        finally:
            if watcher.poll() is None:
                watcher.terminate()
                watcher.communicate(timeout=15)

        # Exercise a second slot on the simulated worker with distinct
        # partitions, private result collection and a verified export.
        run(CLIENT, "run", "-t", "box", "--shard", "2", "--junit", "case-{shard}.xml",
            "--artifact", "source=part-{shard}.rs", "--out", work / "results", "--",
            """test "$XT_SHARD/$XT_SHARDS" = '{shard}/{shards}' &&
            cp src/main.rs part-{shard}.rs &&
            echo '<testsuite name="pilot"><testcase name="part-{shard}"/></testsuite>' >case-{shard}.xml""")
        rows = json.loads(run(CLIENT, "ps", "--all", "--json").stdout)["runs"]
        group = next(r["id"] for r in rows if r.get("shard") and r["shard"]["index"] == 0)
        report = json.loads(run(CLIENT, "results", group, "--json").stdout)["report"]
        assert report["summary"]["tests"] == 2 and len(report["shards"]) == 2
        for part in report["shards"]:
            child = part["run"]
            directory = Path(run(CLIENT, "artifact", child, "source").stdout.strip())
            artifact = directory / f"part-{part['index']}.rs"
            assert artifact.read_bytes() == source.read_bytes()
            record = work / f"{child}.json"
            record.write_text(run(CLIENT, "record", child).stdout)
            run(CLIENT, "verify", record)
            signed = json.loads(record.read_text())["record"]
            assert signed["results"]["artifacts"][0]["sha256"] == hashlib.sha256(source.read_bytes()).hexdigest()
        assert not list((work / "results").rglob("*.xml"))
        print("Two SSH shards returned verified files and a merged report. XML stayed on the worker.")

        for target in ("here", "box"):
            session = run(CLIENT, "session", "-t", target, "--detach", "--name", "pilot", "--ttl", "1m",
                          "--", 'test -t 0 && read a && read b && echo "joined $a $b"').stdout.strip()
            try:
                run(CLIENT, "attach", "pilot", keys="one\n\x1d")
                resumed = run(CLIENT, "attach", session, keys="two\n")
                assert "joined one two" in resumed.stdout
                print(f"The detached terminal on {target} kept the same program and both inputs.")
            finally:
                run(CLIENT, "release", session)
    finally:
        run(CLIENT, "daemon", "stop")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        pilot(Path(directory).resolve())
