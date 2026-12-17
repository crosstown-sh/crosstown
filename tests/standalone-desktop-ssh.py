"""Run a trusted desktop build over OpenSSH to a Linux worker.

Supply a local Docker socket, a cached Alpine image with Bash and a tar of
matching Alpine packages. The test container has no host mounts or network.
OpenSSH runs in inetd mode on a pipe with temporary keys and a pinned host.
Alternatively, --worker uses an explicitly selected trusted Linux SSH login.
Only use a dedicated, idle worker with two spare slots. Never use a rental.
"""

import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import sys
import subprocess
import tempfile
import threading
import time


def checked(cmd, *, cwd=None, env=None, stdin=None, payload=None, code=0, timeout=90):
    result = subprocess.run(
        cmd, cwd=cwd, env=env, stdin=stdin, input=payload, capture_output=True, timeout=timeout
    )
    if result.returncode != code:
        raise RuntimeError(
            f"{Path(cmd[0]).name} exited {result.returncode} (expected {code})\n"
            + (result.stdout[-1000:] + result.stderr[-2000:]).decode(errors="replace")
        )
    return result.stdout


@contextmanager
def host(docker, image, packages, runtime_dir):
    # A real SSH host has an init process to reap orphaned grandchildren
    # when xtd stops the test shell and its foreground sleep together.
    identifier = (
        checked(
            [
                *docker,
                "run",
                "--rm",
                "--init",
                "-d",
                "--pull=never",
                "--network",
                "none",
                "--memory=1200m",
                "--cpus=2",
                "--pids-limit=200",
                *(["--tmpfs", "/run/user:rw,nosuid,nodev,exec,size=768m"] if runtime_dir else []),
                "--entrypoint=/bin/sleep",
                image,
                "600",
            ]
        )
        .decode()
        .strip()
    )
    if not re.fullmatch("[a-f0-9]{64}", identifier):
        raise ValueError("expected a disposable container ID")
    try:
        execute = [*docker, "exec", "-i", identifier]
        with packages.open("rb") as f:
            checked(
                [
                    *execute,
                    "/bin/sh",
                    "-ec",
                    """
                mkdir /tmp/inputs
                cd /tmp/inputs
                tar xf -
                apk --no-network --no-cache add ./*.apk
                # Discard the temporary copies. Cached package files count
                # towards the worker's memory limit during the two-slot test.
                for package in ./*.apk; do unlink "$package"; done
                command -v git bash sshd rustc cargo
                adduser -D -s /bin/bash pilot
                head -c 48 /dev/urandom | sha256sum | awk '{print "pilot:"$1}' | chpasswd
                runtime="/run/user/$(id -u pilot)"
                mkdir -p /home/pilot/.cargo/bin /run/sshd "$runtime"
                chown pilot "$runtime"
                chmod 700 "$runtime"
                mv /usr/bin/rustc /usr/bin/cargo /home/pilot/.cargo/bin/
                ln -s /usr/lib /home/pilot/.cargo/lib
                ssh-keygen -q -t ed25519 -N '' -f /etc/ssh/pilot_host
            """,
                ],
                stdin=f,
            )
        yield execute
    finally:
        checked([*docker, "stop", "-t", "1", identifier], timeout=20)


def ssh(root, execute):
    client = root / "pilot"
    checked(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "trial", "-f", client])
    server = checked(
        [
            *execute,
            "/bin/sh",
            "-ec",
            """
        cat >/etc/ssh/pilot.pub
        cat >/etc/ssh/test.conf <<'CONFIG'
HostKey /etc/ssh/pilot_host
AuthorizedKeysFile /etc/ssh/pilot.pub
AuthenticationMethods publickey
PasswordAuthentication no
KbdInteractiveAuthentication no
AllowUsers pilot
DisableForwarding yes
PermitTTY no
LogLevel ERROR
CONFIG
        /usr/sbin/sshd -t -f /etc/ssh/test.conf
        cat /etc/ssh/pilot_host.pub
    """,
        ],
        payload=client.with_suffix(".pub").read_bytes(),
    )
    known = root / "known_hosts"
    known.write_bytes(b"worker.invalid " + server)
    proxy = root / "proxy"
    proxy.write_text(
        "#!/bin/sh\nexec " + shlex.join([*execute, "/usr/sbin/sshd", "-i", "-f", "/etc/ssh/test.conf"]) + "\n"
    )
    proxy.chmod(0o700)
    return [
        "-F",
        "/dev/null",
        "-i",
        str(client),
        "-o",
        "IdentitiesOnly=yes",
        "-o",
        "IdentityAgent=none",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "UserKnownHostsFile=" + str(known),
        "-o",
        "GlobalKnownHostsFile=/dev/null",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
        "-o",
        "ProxyCommand=" + shlex.quote(str(proxy)),
    ]


@contextmanager
def scratch(host_name, options, runtime_dir):
    # Control connections are independent of the deliberately interrupted
    # data transport. Pin the destination and never use a shared master.
    control = ["/usr/bin/ssh", *options, "--", host_name]

    def run(script, **kwargs):
        return checked([*control, script], timeout=35, **kwargs)

    # Check the login and tool paths before creating anything. Refuse
    # shell banners, relative paths, root logins and non-Linux workers.
    base = '"/run/user/$(id -u)"' if runtime_dir else '"$HOME"'
    preflight = (
        'set -eu; test "$(uname -s)" = Linux; test "$(id -u)" != 0; '
        f'cd {base}; command -v bash git sha256sum >/dev/null; '
    )
    if runtime_dir:
        preflight += (
            'test "$(stat -c %u .)" = "$(id -u)"; test "$(stat -c %a .)" = 700; '
            'test "$(stat -f -c %T .)" = tmpfs; '
            'test "$(df -Pk . | tail -1 | tr -s " " | cut -d" " -f4)" -gt 524288; '
        )
    parent = run(preflight + "pwd -P").decode().removesuffix("\n")
    if not re.fullmatch(r"(?:/[a-zA-Z0-9_-][a-zA-Z0-9_.-]*)+", parent):
        raise RuntimeError("expected a clean SSH login and an absolute scratch parent without spaces")

    nonce = os.urandom(16).hex()
    name = ".xt-pilot-" + nonce
    location = parent + "/" + name
    run(f'set -eu; umask 077; cd {base}; test "$(pwd -P)" = {parent}; '
        f'mkdir {name}; cd {name}; printf %s {nonce} > .owner')

    def remote(script, **kwargs):
        return run(f'set -eu; cd {location}; test "$(cat .owner)" = {nonce}; ' + script, **kwargs)

    try:
        # Linux access(X_OK) observes noexec. Check an empty file without
        # running it before copying any worker binaries.
        remote("touch executable-check; chmod 700 executable-check; "
               "test -x executable-check || { echo 'Choose a scratch filesystem that permits execution' >&2; exit 1; }; "
               "unlink executable-check")
        yield location, remote
    finally:
        # Only the directory created by this invocation. A missing marker,
        # changed parent or symlink prevents deletion.
        run(f'set -eu; cd {base}; test ! -L {name}; test -d {name}; '
            f'test "$(cd {name} && pwd -P)" = {location}; '
            f'test "$(cat {name}/.owner)" = {nonce}; rm -rf -- {name}; test ! -e {name}')


def trial(root, exe, host_name, options, location, remote, container):
    adapter = root / "adapter.py"
    adapter.write_text(ADAPTER)
    transport = [sys.executable, "-I", str(adapter), *options]
    repo = root / "hello"
    repo.mkdir()
    config = root / "targets.toml"
    state = root / "state"
    env = dict(
        PATH="/usr/bin:/bin",
        HOME=str(root),
        XT_CONFIG=str(config),
        XT_STATE_DIR=str(state),
        GIT_CONFIG_NOSYSTEM="1",
        GIT_CONFIG_GLOBAL="/dev/null",
        TMPDIR=str(root),
    )
    # Resolve tools once, before placing the pilot wrapper on PATH.
    search = "$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin"
    login = remote(f'export PATH="{search}" RUSTUP_AUTO_INSTALL=0; uname -sm; rustc --version; command -v cargo')
    platform, rust, cargo = login.decode().splitlines()
    assert re.fullmatch(r"/[a-zA-Z0-9_./-]+/cargo", cargo)
    assert platform.startswith("Linux ")
    version = rust.split()[1]
    assert re.fullmatch(r"\d+\.\d+\.\d+", version)
    print("OpenSSH", platform, rust, flush=True)
    base = f"""[targets.here]
kind="local"
slots=2
auto=false

[targets.worker]
kind="ssh"
host="{host_name}"
work_dir="{location}/work"
pass_env=["CALLER"]
slots=2
ssh={json.dumps(transport)}
"""
    config.write_text(base)

    def xt(*args, **kwargs):
        return checked([exe, *args], env=env, cwd=repo, **kwargs)

    def git(*args):
        return checked(
            ["git", "-c", "user.name=test", "-c", "user.email=test@example.invalid", *args], cwd=repo, env=env
        )

    report = json.loads(xt("doctor", "--ssh", "--json"))
    assert not report["failed"] and len(report["workers"]) == 1
    helper = report["workers"][0]["helper"]
    assert helper["source"] == "app bundle" and helper["os"] == "linux"
    git("init", "-q")
    if container:
        (repo / "rust-toolchain.toml").write_text(f"[toolchain]\nchannel='{version}'\n")
    (repo / "Cargo.toml").write_text("[package]\nname='hello'\nversion='0.1.0'\nedition='2021'\n")
    (repo / "src").mkdir()
    (repo / "src/lib.rs").write_text(
        r"""
#[test]
fn from_client() {
    let input = include_bytes!("../input");
    assert_eq!(input, b"working copy");
    if let Ok(path) = std::env::var("PILOT_RESULT") {
        use std::io::Write;
        let mut output = std::fs::File::create_new(path).unwrap();
        output.write_all(input).unwrap();
        output.write_all(&[0, 255]).unwrap();
        output.write_all(std::env::var("CALLER").unwrap().as_bytes()).unwrap();
    }
}
"""
    )
    (repo / "input").write_text("committed")
    git("add", "-A")
    git("commit", "-qm", "tiny offline project")
    (repo / "input").write_text("working copy")
    cmd = ["run", "-t", "worker", "--", "nice -n 15 cargo test --offline --quiet"]
    if container:
        # The fixture deliberately keeps Cargo out of its default login PATH.
        refused = subprocess.run([exe, *cmd], cwd=repo, env=env, capture_output=True, timeout=60)
        assert refused.returncode == 125 and f"rust@{version}".encode() in refused.stderr, refused.stderr
    remote("mkdir bin tmp")
    config.write_text(base + f"""
[targets.worker.env]
PATH='{location}/bin:{search}'
RUSTUP_AUTO_INSTALL='0'
CARGO_NET_OFFLINE='true'
CARGO_BUILD_JOBS='1'
CARGO_INCREMENTAL='0'
CARGO_PROFILE_TEST_DEBUG='0'
CARGO_HOME='{location}/cargo-home'
TMPDIR='{location}/tmp'
""")
    tools = json.loads(xt("targets", "--probe", "worker"))["software"]["tools"]
    assert tools["rust"] == tools["cargo"] == version, tools
    installed = remote("sha256sum work/helpers/*.xtd")
    assert installed.decode().split()[0] == helper["sha256"]
    print("Verified installed worker", helper["sha256"], "and fresh inventory", version, flush=True)
    output = xt(*cmd)
    assert b"1 passed" in output, output
    result = xt(
        "run",
        "-t",
        "worker",
        "--fetch",
        "result",
        "--artifact",
        "report=result",
        "--out",
        "saved",
        "--",
        'printf "hello\\0world\\n" > result; cat result; exit 23',
        code=23,
    )
    assert result == b"hello\0world\n" == (repo / "saved/fetched/result").read_bytes()
    assert result == (repo / "saved/artifacts/report/result").read_bytes()
    assert b"1 passed" in xt("logs", "--recent", "3", "--search", "1 passed")
    print("Offline Rust test, dirty input, binary stdout, exit 23, fetched file, artifact and log search passed.", flush=True)
    if container:
        git("rm", "rust-toolchain.toml")
    (repo / ".gitignore").write_text("saved/\ntarget/\n")
    git("add", ".gitignore")
    git("commit", "-qm", "allow either CPU to run the suite")
    with config.open("a") as f:
        f.write("\n[intercept]\nsave_output=true\nmove=true\nmove_after='0s'\ntargets=['worker']\n")
    four(root, repo, env, state, remote, xt, location, cargo)


# Run real cargo on each OS. Normalise timing-dependent harness output and
# hold completed tests at a barrier to observe both schedulers simultaneously.
SUITE = r"""#!/bin/bash
set -eu
base=__PILOT_DIR__
real=__CARGO__
if [ "$1" != test ]; then exec "$real" "$@"; fi
export CARGO_TARGET_DIR="$base/build-$CALLER"
export PILOT_RESULT="$base/result-$CALLER"
if ! __PRIORITY__"$real" "$@" --offline --lib --quiet > "$base/build-$CALLER.log" 2>&1; then
    cat "$base/build-$CALLER.log" >&2
    exit 97
fi
grep -q '1 passed' "$base/build-$CALLER.log"
if [ ! -f "$base/direct" ]; then
    echo "$CALLER" >> "$base/ready"
    for i in {1..500}; do
        if [ -f "$base/release" ] || [ -f "$base/release-$CALLER" ]; then break; fi
        sleep 0.1
    done
    test -f "$base/release" || test -f "$base/release-$CALLER"
fi
printf '%s\0hello\n' "$CALLER"
printf 'err %s\n' "$CALLER" >&2
exit "$CALLER"
"""


def four(root, repo, env, state, remote, xt, location, cargo):
    rust = Path(checked(["rustup", "which", "cargo"]).decode().strip())
    tools = root / ".cargo/bin"
    tools.mkdir(parents=True)

    def suite(directory, executable, priority=""):
        return (SUITE.replace("__PILOT_DIR__", shlex.quote(str(directory)))
                .replace("__CARGO__", shlex.quote(str(executable)))
                .replace("__PRIORITY__", priority))

    (tools / "cargo").write_text(suite(root, rust))
    (tools / "cargo").chmod(0o700)
    remote_suite = suite(location, cargo, "nice -n 15 ")
    remote("cat > bin/cargo; chmod 700 bin/cargo", payload=remote_suite.encode())
    xt("setup", "shims")
    path = f"{tools}:{rust.parent}:/usr/bin:/bin"
    direct = []
    files = {}
    (root / "direct").touch()
    for number in range(1, 5):
        test = subprocess.run(
            ["cargo", "test"],
            cwd=repo,
            env=dict(env, PATH=path, CALLER=str(number)),
            capture_output=True,
            timeout=40,
        )
        assert test.returncode == number, test.stderr
        direct.append(test)
        result = root / f"result-{number}"
        files[str(number)] = result.read_bytes()
        assert files[str(number)] == b"working copy\0\xff" + str(number).encode()
        result.unlink()
    (root / "direct").unlink()
    try:
        for cold in (True, False):
            with measure_pressure():
                burst(root, repo, env, state, remote, xt, path, direct, files, cold)
        failure_trials(root, repo, env, state, remote, xt, path, direct)
    finally:
        xt("daemon", "stop")

    no_daemon(root, repo, env, state, path, direct, files)


@contextmanager
def measure_pressure():
    samples = []
    stop = threading.Event()

    def sample():
        while not stop.is_set():
            try:
                level = checked(["/usr/sbin/sysctl", "-n", "kern.memorystatus_vm_pressure_level"], timeout=3)
                samples.append(int(level))
            except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired):
                samples.append(None)
                return
            stop.wait(0.5)

    thread = threading.Thread(target=sample)
    thread.start()
    try:
        yield
    finally:
        stop.set()
        thread.join()
    assert samples and all(v == 1 for v in samples), f"missing or elevated pressure readings: {samples}"
    print(f"Mac memory pressure normal at all {len(samples)} samples.", flush=True)


def no_daemon(root, repo, env, state, path, direct, files):
    # A normal daemon stop allows on-demand restart. Block only this
    # private socket, before admission, so this really tests fail-open.
    gate = state / "daemon/gate"
    until("daemon shutdown", lambda: not gate.exists(), [])
    gate.parent.mkdir(mode=0o700, exist_ok=True)
    with gate.open("x") as guard:
        guard.write("reserved")
    before = set((state / "runs").iterdir())
    (root / "ready").unlink(missing_ok=True)
    (root / "release").touch()
    child = dict(env, PATH=f"{state}/shims:{path}", CALLER="4", CLAUDECODE="1")
    result = subprocess.run(["cargo", "test"], cwd=repo, env=child, stdin=subprocess.DEVNULL,
                            capture_output=True, timeout=40)
    assert result.returncode == direct[3].returncode and result.stdout == direct[3].stdout, result.stderr
    assert result.stderr.endswith(direct[3].stderr) and result.stderr.count(b"running ungated here") == 1
    assert gate.read_text() == "reserved" and set((state / "runs").iterdir()) == before
    assert (root / "ready").read_text().splitlines() == ["4"] and (root / "result-4").read_bytes() == files["4"]
    print("Daemon unavailable before ownership. One ungated run, matching result and warning.", flush=True)


def burst(root, repo, env, state, remote, xt, path, direct, files, cold):
    jobs = []
    try:
        for number in range(1, 5):
            child_env = dict(env, PATH=f"{state}/shims:{path}", CALLER=str(number), CLAUDECODE="1")
            jobs.append(
                subprocess.Popen(
                    ["cargo", "test"],
                    cwd=repo,
                    env=child_env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                )
            )
        end = time.monotonic() + 40
        while True:
            here = (root / "ready").read_text().splitlines() if (root / "ready").exists() else []
            away = remote("cat ready 2>/dev/null || :").decode().splitlines()
            if cold and here and away:
                # First attempts reserve the class until memory is known.
                live = xt("ps", "--all")
                if live.count(b"unmeasured test must run alone") >= 2:
                    assert len(here) == len(away) == 1 and live.count(b" queued ") == 2, live
                    print("Cold start admitted one suite per machine with two waiting.", flush=True)
                    # Model a slow client until the other machine has completed
                    # its measurements. Exercise the learned finish-time choice.
                    remote("touch release")
                    time.sleep(4)
                    break
            elif not cold and len(here) + len(away) == 4:
                break
            for job in jobs:
                if job.poll() is not None:
                    raise RuntimeError(f"early exit {job.returncode}: {job.communicate()}")
            if time.monotonic() > end:
                raise RuntimeError(f"barrier timed out {here} {away}\n{xt('ps', '--all')}")
            time.sleep(0.25)
        if not cold:
            assert len(here) == len(away) == 2 and sorted(here + away) == list("1234"), (here, away)
            start = time.monotonic()
            live = xt("ps", "--all", timeout=5)
            elapsed = time.monotonic() - start
            assert live.count(b" running ") == 4, live
            print("Four simultaneous cargo tests. Local", here, "Linux", away,
                  f"Status read in {elapsed * 1000:.0f} ms.", flush=True)
    finally:
        (root / "release").touch()
        remote("touch release")
        results = [job.communicate(timeout=30) for job in jobs]
        (root / "release").unlink()
        here = (root / "ready").read_text().splitlines()
        away = remote("cat ready").decode().splitlines()
        (root / "ready").unlink()
        remote("unlink release && unlink ready")
    assert sorted(here + away) == list("1234"), (here, away)
    for number in here:
        result = root / f"result-{number}"
        assert result.read_bytes() == files[number]
        result.unlink()
    for number in away:
        assert remote(f"cat result-{number} && unlink result-{number}") == files[number]
    for job, (out, err), expected in zip(jobs, results, direct, strict=True):
        assert job.returncode == expected.returncode, (job.returncode, err)
        assert out == expected.stdout and err.endswith(expected.stderr), (out, err)
        assert all(line.startswith(b"xt: ") for line in err.removesuffix(expected.stderr).splitlines()), err
    print("Four callers matched direct binary output, command stderr, files and exit codes.", flush=True)
    # Every wrapper exits with its caller number. A recent failure search must
    # return each caller once, under the machine that ran the command.
    seen = set()
    for target, numbers in (("here", here), ("worker", away)):
        output = xt("logs", "--recent", str(len(numbers)), "--failed", "--target", target,
                    "--search", "err ", "--first-per-run", "--json")
        lines = [json.loads(line) for line in output.splitlines()]
        assert sorted(line["text"] for line in lines) == sorted("err " + n for n in numbers), lines
        seen.update(line["run"] for line in lines)
    assert len(seen) == 4, seen
    print("Failed log search found four distinct callers on the expected machines.", flush=True)


# Only interrupt the SSH child owned by this test, and only after Linux
# records that the command ran. Other connections can still deliver cleanup.
ADAPTER = r"""
import os
import subprocess
import sys
import time
from pathlib import Path

root = Path(__file__).parent
if (root / "offline").exists():
    (root / "attempted").touch()
    sys.exit(255)
if not (root / "drop").exists() or " 1 offer " not in sys.argv[-1]:
    os.execv("/usr/bin/ssh", ["/usr/bin/ssh", *sys.argv[1:]])
with subprocess.Popen(["/usr/bin/ssh", *sys.argv[1:]]) as child:
    while child.poll() is None:
        if (root / "interrupt").exists():
            child.terminate()
            (root / "disconnected").touch()
            break
        time.sleep(.05)
    child.wait()
sys.exit(255)
"""


def until(label, predicate, jobs):
    end = time.monotonic() + 25
    while not predicate():
        for job in jobs:
            if job.poll() is not None:
                raise RuntimeError(f"{label} early exit {job.returncode} {job.communicate()}")
        if time.monotonic() > end:
            raise RuntimeError("timed out: " + label)
        time.sleep(0.1)


def failure_trials(root, repo, env, state, control, xt, path, direct):
    def start(number, agent=True):
        child = dict(env, PATH=f"{state}/shims:{path}", CALLER=str(number))
        if agent:
            child["CLAUDECODE"] = "1"
        return subprocess.Popen(
            ["cargo", "test"],
            cwd=repo,
            env=child,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )

    def local():
        return (root / "ready").read_text().splitlines() if (root / "ready").exists() else []

    def remote():
        return control("cat ready 2>/dev/null || :").decode().splitlines()

    def queued(n):
        return len(list((state / "queue").glob("*.json"))) == n

    (root / "offline").touch()
    jobs = []
    try:
        jobs.extend([start(1), start(2)])
        until("two local jobs", lambda: len(local()) == 2, jobs)
        jobs.append(start(3))
        until("agent waiting for an unreachable worker", lambda: queued(1) and (root / "attempted").exists(), jobs)
        jobs.append(start(4, agent=False))
        until("person behind waiting agent", lambda: queued(2), jobs)
        (root / "release-1").touch()
        until("person takes next slot", lambda: len(local()) == 3, jobs[1:])
        assert local()[2] == "4" and queued(1) and not remote(), local()
    finally:
        (root / "release").touch()
        results = [job.communicate(timeout=30) for job in jobs]
        (root / "offline").unlink()
    for job, (out, err), expected in zip(jobs, results, direct, strict=True):
        assert (job.returncode, out) == (expected.returncode, expected.stdout) and err.endswith(expected.stderr), (
            err
        )
    assert local()[3:] == ["3"] and not remote(), local()
    print("Worker unreachable. All four ran here, person before waiting agent.", flush=True)
    for file in ("ready", "release", "release-1", "result-1", "result-2", "result-3", "result-4"):
        (root / file).unlink()
    xt("targets", "--probe", "worker")
    xt("hold", "here")
    (root / "drop").touch()
    job = start(4)
    try:
        until("remote command executed", lambda: remote() == ["4"], [job])
        (root / "interrupt").touch()
        until("OpenSSH disconnect", lambda: (root / "disconnected").exists(), [])
        # Make a local retry possible while the remote command is still
        # waiting. xt should stop the running process over a new connection.
        xt("release", "here")
        (root / "release").touch()
        out, err = job.communicate(timeout=35)
    finally:
        control("touch release")
        if job.poll() is None:
            job.communicate(timeout=30)
    assert job.returncode == 125 and not out, (job.returncode, out, err)
    if b"worker cleanup pending" in err:
        raise AssertionError(err)
    assert b"lost the connection to worker; the run there was stopped" in err or b"worker stream lost" in err, err
    assert not local() and remote() == ["4"] and queued(0), (local(), remote())
    (root / "drop").unlink()
    assert xt("run", "-t", "worker", "--", "printf recovered") == b"recovered"
    print("Lost live SSH stream after launch. Exit 125, one Linux execution, no local replay.", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--docker-socket", type=Path)
    source.add_argument("--worker", help="Dedicated Linux SSH alias or user@alias with a trusted host key")
    parser.add_argument("--runtime-dir", action="store_true", help="Use the Linux user's private runtime tmpfs")
    parser.add_argument("--identity", type=Path, help="Existing private SSH identity file for --worker")
    parser.add_argument("--image")
    parser.add_argument("--packages", type=Path)
    parser.add_argument("--xt", type=Path, required=True)
    args = parser.parse_args()
    if not __debug__ or sys.platform != "darwin":
        parser.error("run on macOS without -O")
    if args.identity and (not args.worker or not args.identity.is_file()):
        parser.error("--identity needs --worker and an existing identity file")
    exe = args.xt.resolve(strict=True)
    print("Client SHA-256", hashlib.sha256(exe.read_bytes()).hexdigest(), flush=True)

    def exercise(root, name, options):
        defaults = [
            "BatchMode=yes", "StrictHostKeyChecking=yes", "UpdateHostKeys=no",
            "ControlMaster=no", "ControlPath=none", "ConnectTimeout=8",
            "ClearAllForwardings=yes", "ForwardAgent=no", "PermitLocalCommand=no", "RequestTTY=no",
        ]
        opts = [*("-o" + setting for setting in defaults), *options]
        with scratch(name, opts, args.runtime_dir) as (location, remote):
            trial(root, exe, name, opts, location, remote, bool(args.docker_socket))

    with tempfile.TemporaryDirectory(prefix="xt-ssh-", dir="/tmp") as temp:
        root = Path(temp).resolve()
        if args.worker is not None:
            if args.image or args.packages or not re.fullmatch(r"(?:[\w][\w.-]*@)?[\w][\w.-]*", args.worker, re.ASCII):
                parser.error("use an SSH login without flags, image or package options")
            options = ["-oIdentitiesOnly=yes", "-i", str(args.identity.resolve())] if args.identity else []
            exercise(root, args.worker, options)
        else:
            if not args.docker_socket.is_socket() or not args.image or not args.packages:
                parser.error("supply the local Docker socket, image and packages")
            docker = [shutil.which("docker"), "--host", "unix://" + str(args.docker_socket.resolve())]
            with host(docker, args.image, args.packages, args.runtime_dir) as execute:
                exercise(root, "pilot@worker.invalid", ssh(root, execute))
