"""Local provider with both the xt JSON contract and a fictional vendor CLI."""
import json
import os
import sys
import time
from pathlib import Path

root = Path(sys.argv[1])
# Emulate atomic provider inventory updates when several slots start together.
if (root / "atomic-inventory").exists():
    import fcntl
    guard = (root / "atomic-inventory").open()
    fcntl.flock(guard, fcntl.LOCK_EX)
if (root / "check-login").is_file():
    assert os.environ["STUDIO_AUTH"] == "ccipat_test_token_123"
db = root / "resources.json"
fault = root / "fault"
mode = fault.read_text() if fault.exists() else ""
machines = json.loads(db.read_text()) if db.exists() else {}
protocol = len(sys.argv) == 2
assert "SHOULD_NOT_LEAK" not in os.environ and "XT_STATE_DIR" not in os.environ
if protocol:
    req = json.load(sys.stdin)
    assert req["version"] == 1
    assert set(req) <= {"watchdog", "version", "account", "operation", "name", "id", "expires_at", "offer", "lease"}
    op = req["operation"]
    account = req["account"]
    name = req.get("name")
    lease = req.get("lease")
    reply = {"version": 1, "ok": True, "operation": op, "account": account, "name": name, "lease": lease}
else:
    op, account, *args = sys.argv[2:]
    reply = {}
assert account == "test"
with (root / "calls").open("a") as f:
    print(op, file=f)

endpoint = root / "endpoint.json"
if (root / "probed").exists() and (root / "next-endpoint.json").exists():
    endpoint = root / "next-endpoint.json"
if endpoint.exists():
    for instance in machines.values():
        instance.update(json.loads(endpoint.read_text()))

if (root / "probed").exists():
    for instance in machines.values():
        if mode == "new-address":
            instance["address"] = "replacement.invalid"
        elif mode == "new-id":
            instance["id"] = "foreign"

if op == "list":
    if mode == "wrong-version":
        reply["version"] = 2
    if mode == "wrong-account":
        reply["account"] = "other"
    if mode == "broken-list":
        print("PRIVATE-CREDENTIAL", file=sys.stderr)
        sys.exit(8)
    reply["machines"] = list(machines.values())
    offer = req["offer"]["size"] if protocol else (args[0] if args else None)
    if offer:
        with (root / "offers").open("a") as f:
            print(offer, file=f)
        available = offer != "full" and mode != "sold-out"
        reply["available" if protocol else "can_create"] = "yes" if mode == "uncertain" else available
elif op in ("acquire", "create"):
    if protocol:
        expires, size = req["expires_at"], req["offer"]["size"]
    else:
        name, lease, expires, size, *extra = args
    assert size == "large; echo $(false)"
    assert int(expires) > time.time()
    assert name not in machines
    m = {"name": name, "account": account, "lease": lease, "id": "box-" + name, "expires_at": int(expires),
         "address": "-oProxyCommand=bad" if mode == "bad-address" else "builder.invalid"}
    if mode == "wrong-tag":
        m["lease"] = "foreign"
    machines[name] = m
    db.write_text(json.dumps(machines))
    policy = req.get("watchdog") if protocol else (json.loads(extra[0]) if extra else None)
    if policy:
        assert policy["expires_at"] == int(expires)
        assert len(policy["public_key"]) == 64 and policy["ttl"] == 6
        boot = {"binding": {"account": account, "id": m["id"], "lease": lease,
                            "name": name, "watchdog": policy},
                "stop": [sys.executable, str(Path(__file__).with_name("fake-watchdog-stop.py")), str(root)]}
        (root / "boot.tmp").write_text(json.dumps(boot))
        (root / "boot.tmp").rename(root / "boot.json")
        if mode != "no-watchdog":
            for _ in range(180):
                if Path(policy["socket"]).is_socket():
                    break
                time.sleep(0.05)
    if mode == "lost-create":
        sys.exit(7)
    if mode == "stall":
        time.sleep(60)
    if mode == "waiting":
        parent = os.getppid()
        for _ in range(100):
            if os.getppid() != parent:
                break
            time.sleep(0.05)
        sys.exit(7)
    if protocol:
        reply.update(m)
    else:
        reply["machine"] = m
elif op == "inspect":
    assert req["offer"]["size"] == "large; echo $(false)"
    if name in machines:
        reply.update(machines[name], state="present")
        if mode == "mismatch":
            reply["id"] = "someone-else"
    else:
        reply.update(state="absent", seconds=62, id=req["id"])
elif op in ("release", "delete"):
    if protocol:
        assert req["offer"]["size"] == "large; echo $(false)"
        identifier = req["id"]
        assert machines[name]["id"] == identifier and machines[name]["lease"] == lease
    else:
        identifier, = args
        name, = [k for k, m in machines.items() if m["id"] == identifier]
    if mode == "rename":
        machines[name]["name"] = "renamed"
        db.write_text(json.dumps(machines))
    elif mode != "delayed":
        del machines[name]
        db.write_text(json.dumps(machines))
    if mode == "lost-release":
        sys.exit(6)
    reply["id"] = identifier
else:
    raise ValueError(op)
if protocol and (root / "capture-wire").exists():
    with (root / "wire.jsonl").open("a") as f:
        print(json.dumps(req), file=f)
        print(json.dumps(reply), file=f)
print(json.dumps(reply))
