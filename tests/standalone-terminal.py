"""Exercise native reattachment in real PTYs on an isolated tmux server."""
import json
import os
from pathlib import Path
import select
import shlex
import shutil
import subprocess
import tempfile
import time

project = Path(__file__).resolve().parents[1]
xt = Path(os.environ.get("XT_TEST_BINS", project / "target/standalone-check/release")).resolve() / "xt"
tmux = shutil.which("tmux")
assert tmux and xt.is_file(), "Requires tmux and matching xt and xtd binaries"


def trial(target):
    with tempfile.TemporaryDirectory(prefix="xt-terminal-") as name:
        root = Path(name).resolve()
        repo = root / "repo"
        repo.mkdir()
        config = root / "targets.toml"
        config.write_text(f'''[targets.here]
kind="local"
auto=false
slots=1
[targets.box]
kind="ssh"
host="placeholder.invalid"
work_dir="{root / 'worker'}"
ssh=["{project / 'tests/fake-ssh'}"]
slots=1
''')
        env = dict(PATH="/usr/bin:/bin", HOME=str(root), TMPDIR=str(root), SHELL="/bin/sh",
                   XT_CONFIG=str(config), XT_STATE_DIR=str(root / "state"), GIT_CONFIG_NOSYSTEM="1")

        def run(*args, check=True):
            return subprocess.run(args, check=check, env=env, cwd=repo, stdin=subprocess.DEVNULL,
                                  timeout=20, text=True, stdout=subprocess.PIPE).stdout

        def mux(*args, check=True):
            return run(tmux, "-f", "/dev/null", "-S", root / "mux", *args, check=check)

        def wait(read, ready):
            until = time.monotonic() + 15
            while time.monotonic() < until:
                result = read()
                if ready(result):
                    return result
                time.sleep(0.06)
            raise AssertionError((target, result[-500:]))

        run("git", "init", "-q", "-b", "main")
        run("git", "-c", "user.name=test", "-c", "user.email=test@example.invalid",
            "commit", "--allow-empty", "-qm", "initial")
        # A historical cursor query must never elicit a new terminal reply.
        command = r"""printf 'shell> \033[?1049h\033[H\033[32mheading\033[0m\033[?2004h\033[?1h\033]0;%1100000s\007\033[6n\033[3;7Hready' ''
read first
printf '\033[4;5Honce:%s' "$first"
read second
printf '\033[?1049l\033[0mreceived:%s,%s\n' "$first" "$second"
exit 23"""
        lease = run(xt, "session", "-t", target, "--ttl", "90s", "--detach", "--", command).strip()
        try:
            session = json.loads(run(xt, "sessions", "--json"))["sessions"][0]
            log = root / "state/runs" / session["run"] / "log"
            transcript = wait(lambda: log.read_bytes() if log.exists() else b"", lambda b: b.endswith(b"ready"))
            # Non-interactive readers keep their exact byte tail, even when
            # it begins in the middle of a very large control string.
            tail = transcript[-(1 << 20):]
            assert len(tail) == 1 << 20
            with subprocess.Popen([xt, "attach", lease], cwd=repo, env=env,
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE) as reader:
                collected = bytearray()
                try:
                    while len(collected) < len(tail):
                        assert select.select([reader.stdout], [], [], 10)[0], "pipe tail timed out"
                        chunk = os.read(reader.stdout.fileno(), 65536)
                        assert chunk
                        collected.extend(chunk)
                    assert collected == tail
                    extra, _ = reader.communicate(b"\x1d", timeout=10)
                    assert not extra and reader.returncode == 0
                finally:
                    if reader.poll() is None:
                        reader.kill()
            pane = lambda: mux("capture-pane", "-p").rstrip()
            info = lambda: mux("display-message", "-p", "#{alternate_on}:#{cursor_x}:#{cursor_y}:#{keypad_cursor_flag}").strip()
            attach = shlex.join([str(xt), "attach", lease])
            mux("new-session", "-d", "-x", "80", "-y", "24", "-s", "trial", "-c", str(repo),
                f'{attach}; echo detached-$?; read again; {attach}; echo exited-$?; read wait')
            view = wait(pane, lambda v: "ready" in v)
            assert view == "heading\n\n      ready", repr(view)
            assert info() == "1:11:2:1", info()
            assert "\x1b[" in mux("capture-pane", "-ep")
            mux("send-keys", "alpha", "Enter")
            wait(pane, lambda v: "once:alpha" in v)
            mux("send-keys", "C-]")
            wait(pane, lambda v: "detached-0" in v)
            assert info().startswith("0:") and info().endswith(":0"), info()
            mux("resize-window", "-x", "95", "-y", "28")
            mux("send-keys", "Enter")
            view = wait(pane, lambda v: "once:alpha" in v)
            assert view.startswith("heading\n\n      ready") and view.count("once:alpha") == 1, repr(view)
            mux("send-keys", "beta", "Enter")
            view = wait(pane, lambda v: "exited-23" in v)
            assert "received:alpha,beta" in view, repr(view)
            assert log.read_bytes().count(b"received:alpha,beta") == 1
            print(target, "restored both screens, cursor, input modes and exit 23 across two attachments")
        finally:
            mux("kill-server", check=False)
            run(xt, "release", lease, check=False)


for destination in ("here", "box"):
    trial(destination)
