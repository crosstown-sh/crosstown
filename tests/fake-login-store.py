"""Disposable test double for the provider credential helper. Never use with real tokens."""
import json
import os
from pathlib import Path
import sys

root, op, key = sys.argv[1:]
assert key.startswith("provider-login/v1/")
assert "STUDIO_AUTH" not in os.environ and "XT_STATE_DIR" not in os.environ
path = Path(root) / ("fixture-" + key.split("/")[-1])
with (Path(root) / "helper-events").open("a") as f:
    print(op, file=f)
if op == "store":
    data = sys.stdin.buffer.read()
    assert json.loads(data)["account"] == key
    if (Path(root) / "slow-store").exists():
        import time
        (Path(root) / "storing").touch()
        for _ in range(140):
            if (Path(root) / "proceed").exists():
                break
            time.sleep(.05)
        else:
            raise TimeoutError()
    path.write_bytes(data)
elif op == "get":
    sys.stdout.buffer.write(path.read_bytes())
elif op == "erase":
    path.unlink()
else:
    raise AssertionError(op)
