"""A simulated identity-checked stop, with no access to provider APIs."""
from pathlib import Path
import json
import os
import sys

root = Path(sys.argv[1])
assert "XT_CONFIG" not in os.environ
request = json.load(sys.stdin)
assert request["operation"] == "stop" and request["version"] == 1
db = root / "resources.json"
machines = json.loads(db.read_text())
name = request["name"]
if name in machines:
    assert all(request[k] == machines[name][k] for k in ("account", "id", "lease", "name"))
calls = root / "stops"
with calls.open("a") as f:
    print(json.dumps(request), file=f)
if (root / "bad-receipt").exists() and len(calls.read_text().splitlines()) == 1:
    request["id"] = "wrong-id"
else:
    machines.pop(name, None)
    db.write_text(json.dumps(machines))
reply = dict(request, ok=True)
if (root / "capture-wire").exists():
    (root / "stop-receipt.json").write_text(json.dumps(reply))
print(json.dumps(reply))
