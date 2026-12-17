#!/usr/bin/python3
"""Fixture for Docker CLI lifecycle faults. It never executes guest code."""
import json
import os
from pathlib import Path
import sys
import time

_, host, url, category, *args = sys.argv
assert host == "--host" and url.startswith("unix:///")
assert not {"XT_KEY", "XT_CONFIG", "DOCKER_CONTEXT", "DOCKER_HOST", "PRIVATE"}.intersection(os.environ)
root = Path(url[7:]).parent
mode = (root / "mode").read_text() if (root / "mode").exists() else ""
db = root / "engine.json"
cid = "c" * 64
op = category if category != "container" else args.pop(0)
with (root / "calls").open("a") as log:
    print(op, file=log)

def arg(key):
    return args[args.index(key) + 1]

if op == "info":
    print("changed" if mode == "changed-engine" and db.exists() else "fixture")
elif op == "image" and args[0] in ("ls","pull"):
    with (root / "calls").open("a") as log:
        print(args[0], file=log)
    if args[0] == "ls":
        assert args[1:] == ["--all","--no-trunc","--quiet"]
        if mode == "broken-list":
            sys.exit(12)
        if (root / "cached").exists():
            print("sha256:" + "a"*64)
    else:
        assert args[1:] == ["--quiet","--platform","linux/arm64","registry.example/team/runner@sha256:" + "b"*64]
        if mode == "stalled-pull":
            time.sleep(60)
        if mode == "failed-pull":
            print("registry.example fixture-secret", file=sys.stderr)
            sys.exit(9)
        if mode == "withdraw-pull":
            policy = root / "host/container.toml"
            if not policy.exists():
                policy = root / "targets.toml"
            policy.write_text(policy.read_text().replace("team/runner","team/other"))
        if mode == "slow-pull":
            time.sleep(.8)
        (root / "cached").touch()
elif op == "image" and "@" in args[-1]:
    assert args[0] == "inspect" and args[-1] == "registry.example/team/runner@sha256:" + "b"*64
    print("sha256:" + ("f" if mode == "wrong-manifest" else "a")*64)
elif op == "image":
    assert args[0] == "inspect"
    print(args[-1], "linux", "arm64" if mode != "wrong-arch" else "amd64")
    if mode == "withdraw":
        policy = root / "host/container.toml"
        policy.write_text(policy.read_text().replace("a"*64, "b"*64))
elif op == "create":
    assert not db.exists() and "--pull=never" in args and "--read-only" in args
    assert "--cgroupns=private" in args and "--no-healthcheck" in args and "--cap-drop=ALL" in args and "--security-opt=no-new-privileges" in args
    assert args.count("--mount") == 1 and arg("--network") == "none"
    assert args[-2] == "sha256:" + "a"*64 and arg("--entrypoint") == "/bin/sh"
    assert not any("fixture-secret" in a for a in args)
    directory = Path(arg("--mount").split(",")[1][4:])
    assert directory.name == "sandbox" and (directory / "launch").exists()
    item = dict(Id=cid, Name="/" + arg("--name"), Config=dict(Image=args[-2], User=arg("--user"),
                Labels={"sh.crosstown.claim": arg("--label").split("=")[1]}),
                State=dict(Status="created", Error=""), Mounts=[dict(Type="bind",Destination="/xt",Source=str(directory))],
                HostConfig=dict(CgroupnsMode="private",NetworkMode=arg("--network"),ReadonlyRootfs=True,Privileged=False,
                                CapDrop=["ALL"],SecurityOpt=["no-new-privileges"],PidsLimit=512))
    db.write_text(json.dumps(item))
    if mode == "tighten-runtime":
        (root / "host/queue.toml").write_text("slots=1\nminimum_runtime='vm'\n")
    if mode == "lost-create":
        sys.exit(7)
    if mode == "slow-create":
        time.sleep(1.6)
    print(cid)
elif op == "ls":
    assert arg("--filter").startswith(("id="+cid, "name=^/xt-")) and "--no-trunc" in args
    if db.exists():
        print(cid)
else:
    assert args[-1] == cid and db.exists()
    item = json.loads(db.read_text())
    if op == "inspect":
        if mode == "wrong-claim":
            item["Config"]["Labels"]["sh.crosstown.claim"] = "other"
        if mode == "wrong-network":
            item["HostConfig"]["NetworkMode"] = "bridge"
        if mode == "wrong-bind":
            item["Mounts"][0]["Source"] = "/"
        if mode == "wrong-id":
            item["Id"] = "b"*64
        print(json.dumps(item))
    elif op == "start":
        assert item["State"]["Status"] == "created" and "--attach" in args
        item["State"].update(Status="exited", ExitCode=17)
        db.write_text(json.dumps(item))
        src = Path(item["Mounts"][0]["Source"]) / "src"
        (src.parent / "measurement").write_text("17 10000000 12345\n" if mode != "bad-peak" else "0 123 456\n")
        if mode == "worker":
            assert (src / "a.txt").read_text() == "a1\n"
            assert "fixture-secret" in (src.parent / "launch").read_text()
            (src / "worker.bin").write_bytes(b"worker\0file")
        if mode == "link":
            (src / "output").symlink_to(root / "private")
        print("trial")
        sys.exit(2 if mode == "lost-start" else 17)
    elif op == "rm":
        assert "--force" in args and "--volumes" in args
        if mode == "cannot-remove":
            sys.exit(7)
        db.unlink()
        if mode == "lost-remove":
            sys.exit(8)
        print(cid)
    else:
        raise AssertionError(op)
