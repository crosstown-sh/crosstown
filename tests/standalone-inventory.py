"""Check local hardware discovery and tag matching using only disposable state."""

import json
import os
from pathlib import Path
import subprocess
import tempfile


CLIENT = Path(__file__).resolve().parents[1] / "target/standalone-check/release/xt"


def trial(root):
    config = root / "targets.toml"
    config.write_text("""
[providers.local]
tags = ["pool=studio", "sdk=16.10"]

[targets.here]
kind = "local"
tags = ["render", "sdk=19.2", "trust:rented"]
""")
    env = dict(
        HOME=str(root),
        PATH="/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
        XT_CONFIG=str(config),
        XT_STATE_DIR=str(root / "state"),
    )
    headless = os.environ.get("XT_TEST_HEADLESS_SHELL")
    if headless:
        # The Mac shell locates its resources beside the invoked executable.
        binary = Path(headless).resolve(strict=True)
        assert binary.name in ("chrome-headless-shell", "chromium-headless-shell")
        env["PATH"] = str(binary.parent) + os.pathsep + env["PATH"]

    def call(*args, expect=0):
        job = subprocess.run(
            [CLIENT, *args], env=env, cwd=root, stdin=subprocess.DEVNULL,
            capture_output=True, text=True, timeout=30
        )
        assert job.returncode == expect, (args, job.returncode, job.stderr)
        return job.stdout

    inv = json.loads(call("targets", "--probe", "here"))["software"]
    target, = json.loads(call("targets", "--json"))["targets"]
    assert target["provider_tags"] == ["pool=studio", "sdk=16.10"]
    assert target["target_tags"] == ["render", "sdk=19.2", "trust:rented"]
    assert target["capabilities"]["trust"] == "own"
    assert "git" in inv["tools"]
    tags = set(target["observed_tags"])
    assert tags.isdisjoint(target["tags"])
    expected = {f"{name}={version}" for name, version in inv["tools"].items()}
    expected.update("simulator." + r.replace("-", "=") for r in inv["simulator_runtimes"])
    assert tags == expected
    print("Observed", ", ".join(sorted(tags)))
    print("Unverified", ", ".join(inv.get("unverified", [])) or "none")

    def check(*needs, allowed=True):
        args = [part for need in needs for part in ("--need", need)]
        result = call("run", "-t", "here", *args, "--", "echo admitted" if allowed else "touch ran",
                      expect=0 if allowed else 125)
        assert not (root / "ran").exists()
        if allowed:
            assert result.strip() == "admitted"

    check("pool=studio", "render", "sdk>=16.2", "sdk<17")
    check("sdk>=17", "sdk<19", allowed=False)
    check("trust:rented", allowed=False)
    check("tool:git@" + inv["tools"]["git"])
    check("tool:git@999", allowed=False)
    if headless:
        version = inv["tools"]["browser"]
        need = "tool:browser@" + version
        check(need, "browser=" + version)
        check("tool:browser@999", allowed=False)
        html = call(
            "run", "-t", "here", "--timeout", "15s", "--need", need, "--",
            binary.name, "--headless", "--no-first-run",
            "--disable-background-networking", "--user-data-dir=" + str(root / "profile"),
            "--dump-dom", "data:text/html,<body><script>document.body.textContent=6*7</script>"
        )
        assert "<body>42</body>" in html, html
        print("Headless shell", version, "rendered a local page through xt.")
    # Check the observed values again through admission. Do not start a
    # simulator, change a toolchain or install an SDK.
    for label in sorted(tags):
        if label.startswith(("git=", "node=", "xcode=", "simulator.")):
            check(label)
    print("Configured, inherited and measured tags passed the local placement checks.")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="xt-inventory-") as work:
        trial(Path(work).resolve())
