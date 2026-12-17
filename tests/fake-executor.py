"""Disposable command-only provider. Its only input tree is a Git pack."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys
import time
import zipfile

root = Path(sys.argv[1])
req = json.load(sys.stdin)
assert req["version"] == 1 and req["account"] == "demo"
assert req["runtime"] in ("container", "host", "vm")
assert "XT_CONFIG" not in os.environ and "DO_NOT_FORWARD" not in os.environ
assert os.environ["STUDIO_AUTH"] == "fixture-credential"
op = req["operation"]
mode = (root / "mode").read_text() if (root / "mode").exists() else ""
with (root / "calls").open("a") as log:
    print(op, file=log)
reply = dict(version=1, operation=op, ok=True, account="demo")
# Simulate an adapter attestation only. The fixture executes locally.
if "egress" in req:
    assert op in ("list", "submit") and req["runtime"] in ("container", "vm")
    if op == "list":
        if mode != "no-support":
            reply.update(egress=req["egress"], egress_supported=mode != "refused")
        if mode == "changed-policy":
            reply["egress"] = ["other.example"]
    else:
        if mode != "no-ack":
            reply.update(egress=req["egress"], egress_enforced=mode != "unprotected")
        if mode == "extra-host":
            reply["egress"] = req["egress"] + ["extra.example"]
# Exercise the adapter contract using synthetic values supplied only by
# the simulated provider. The client can ask for names, never values.
vault = {"ALLOWED_TOKEN":"provider-only-value", "NOTE":"private-memo", "PACKAGE_KEY":"synthetic-key"}
if "secret_names" in req:
    names = req["secret_names"]
    assert op in ("list","submit") and not (set(vault) & os.environ.keys())
    assert not any(value in json.dumps(req) for value in vault.values())
    if op == "list":
        if mode != "no-vault":
            reply.update(secret_names=names, secrets_available=all(k in vault for k in names))
            if mode == "other-names":
                reply["secret_names"] = names + ["UNEXPECTED"]
    else:
        assert all(k in vault for k in names)
        if mode != "no-binding":
            reply.update(secret_names=names, secrets_bound=mode != "unbound")
            if mode == "other-binding":
                reply["secret_names"] = []
db = root / "inventory.json"
jobs = json.loads(db.read_text()) if db.exists() else {}
name = req.get("name")
if name:
    reply.update(name=name, lease=req["lease"], id=req["id"])
    if name in jobs:
        assert req["lease"] == jobs[name]["lease"]
        assert req["id"] is None or req["id"] == jobs[name]["id"]
        assert jobs[name]["offer"] == req["offer"]
        reply.update(id=jobs[name]["id"])
assert "data" not in req or op in ("collect", "submit")


def save():
    tmp = db.with_suffix(".tmp")
    tmp.write_text(json.dumps(jobs))
    tmp.replace(db)


def run(data):
    assert "fixture-credential" not in json.dumps(data)
    tree = root / name
    tree.mkdir()
    env = dict(PATH="/usr/bin:/bin:/usr/sbin:/sbin", HOME=str(tree), XT_ROOT=str(tree))
    git = ["git", "-C", str(tree)]
    sp.run(git + ["init", "-q"], env=env, check=True)
    with open(data["pack"], "rb") as source:
        sp.run(git + ["index-pack", "--stdin"], stdin=source, stdout=sp.DEVNULL, env=env, check=True)
    sp.run(git + ["checkout", "--detach", "-q", data["commit"]], env=env, check=True)
    assert sp.check_output(git + ["rev-list", "--count", "HEAD"], env=env).strip() == b"1"
    env.update({k:vault[k] for k in req.get("secret_names",[])})
    cwd = tree / data["directory"]
    command = "set -ae\n" + data["environment"] + "\n" + (data["setup"] or "") + "\nset +e\n" + data["command"]
    assert data["deadline_ms"] > int(time.time() * 1000)
    out = sp.run(["bash", "-c", command], cwd=cwd, env=env, capture_output=True, timeout=10)
    output = root / (name + ".zip")
    with zipfile.ZipFile(output, "w") as archive:
        archive.writestr("stdout", out.stdout)
        archive.writestr("stderr", out.stderr)
        results = data["results"]
        globs = data["fetch"] + results["junit"] + results["defaults"] + [a["pattern"] for a in results["artifacts"]]
        visited = set()
        for pattern in globs:
            for path in cwd.glob(pattern):
                for file in path.rglob("*") if path.is_dir() else [path]:
                    if file.is_file() and not file.is_symlink() and file not in visited:
                        visited.add(file)
                        archive.write(file, "files/" + str(file.relative_to(cwd)))
        if mode == "escape":
            archive.writestr("files/../secret", b"bad")
        if mode == "extra":
            archive.writestr("files/not-requested", b"bad")
    return dict(state="finished", exit=out.returncode, sha256=hashlib.sha256(output.read_bytes()).hexdigest())


if op == "list":
    if mode == "pause-list":
        for _ in range(240):
            if (root / "continue").exists():
                break
            time.sleep(0.05)
        else:
            sys.exit(12)
    reply.update(jobs=list(jobs.values()), available=req["offer"]["size"] != "full")
    reply.update(destination="private-runner", private=True)
    if mode == "public":
        reply.update(private=False)
    if mode == "unknown-privacy":
        del reply["private"]
    if mode == "unknown-destination":
        del reply["destination"]
    if mode == "bad-list":
        print("fixture-credential", file=sys.stderr)
        sys.exit(8)
elif op == "submit":
    assert name not in jobs and req["id"] is None
    assert req["data"]["destination"] == "private-runner"
    reply.update(destination="private-runner", private=True)
    if mode == "destination-changed":
        reply.update(destination="other")
    assert req["expires_at"] > time.time()
    jobs[name] = dict(account="demo", name=name, id="task-" + name, lease=req["lease"],
                      state="running", offer=req["offer"])
    save()
    reply.update(id=jobs[name]["id"], expires_at=req["expires_at"])
    if mode != "running":
        jobs[name].update(run(req["data"]))
        save()
    if mode == "lost-submit":
        sys.exit(9)
elif op == "inspect":
    if name in jobs:
        reply.update(jobs[name])
        if mode == "changed-result":
            reply.update(sha256="f" * 64)
        if mode == "wrong-id":
            reply.update(id="foreign")
        if mode == "wrong-lease":
            reply.update(lease="foreign")
        if mode == "lost-inspect":
            sys.exit(7)
    else:
        reply.update(state="absent", seconds=99999 if mode == "overcharge" else 61)
elif op == "collect":
    assert jobs[name]["state"] == "finished"
    assert req["data"]["sha256"] == jobs[name]["sha256"]
    if mode == "lost-collect":
        sys.exit(8)
    dest = Path(req["data"]["path"])
    shutil.copyfile(root / (name + ".zip"), dest)
    if mode == "corrupt":
        dest.write_bytes(b"broken output")
elif op == "cancel":
    assert jobs[name]["state"] == "running"
    jobs[name]["state"] = "cancelled"
    save()
    if mode == "lost-cancel":
        sys.exit(7)
elif op == "release":
    assert jobs[name]["state"] in ("finished", "cancelled")
    if mode != "delayed":
        jobs.pop(name)
        save()
        if (root / name).exists():
            shutil.rmtree(root / name)
        (root / (name + ".zip")).unlink(missing_ok=True)
    if mode == "lost-release":
        sys.exit(8)
else:
    raise AssertionError(op)
if (root / "capture").exists():
    with (root / "wire.jsonl").open("a") as capture:
        print(json.dumps(req), json.dumps(reply), sep="\n", file=capture)
print(json.dumps(reply))
