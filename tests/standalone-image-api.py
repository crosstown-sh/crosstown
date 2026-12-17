"""Use the real Docker CLI with a temporary Unix socket. No daemon or registry."""
import json
import os
from http.server import BaseHTTPRequestHandler
from pathlib import Path
import re
import shutil
import socketserver
import subprocess
import tempfile
import threading
from urllib.parse import urlsplit, parse_qs, unquote

project = Path(__file__).resolve().parents[1]
xt = Path(os.environ.get("XT_TEST_BINS", project / "target/standalone-check/release")).resolve() / "xt"
client = shutil.which("docker")
assert client
image = "sha256:" + "a" * 64
manifest = "sha256:" + "b" * 64
repository = "registry.example/team/runner"
reference = repository + "@" + manifest
requests = []
errors = []
pulled = False


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, data, status=200):
        raw = data if isinstance(data, bytes) else json.dumps(data).encode() + b"\n"
        self.send_response(status)
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Content-Type", "application/json" if not isinstance(data,bytes) else "text/plain")
        self.send_header("API-Version", "1.47")
        self.send_header("Ostype", "linux")
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(raw)

    def request_api(self):
        global pulled
        url = urlsplit(self.path)
        path = re.sub(r"^/v[0-9.]+/", "/", unquote(url.path))
        query = parse_qs(url.query)
        requests.append((path, query))
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if path == "/_ping":
            self.reply(b"OK")
        elif path == "/info":
            self.reply({"ID":"temporary-engine","OSType":"linux","Architecture":"aarch64"})
        elif path == "/images/json":
            self.reply([{"Id":image,"RepoDigests":[reference],"RepoTags":[]}] if pulled else [])
        elif path == "/images/create":
            assert self.command == "POST" and not pulled
            assert query.get("fromImage") == [repository] and query.get("tag") == [manifest], query
            assert query.get("platform") == ["linux/arm64"], query
            pulled = True
            self.reply({"status":"Downloaded pinned test image"})
        elif path in ["/images/" + selected + "/json" for selected in (image,reference)]:
            assert pulled
            self.reply({"Id":image,"Os":"linux","Architecture":"arm64","RepoDigests":[reference]})
        elif path == "/containers/create":
            # The intent to launch by immutable ID is the final assertion.
            # Always refuse so this mock cannot simulate a successful job.
            assert pulled
            plan = json.loads(body)
            assert plan["Image"] == image and plan["HostConfig"]["NetworkMode"] == "none"
            self.reply({"message":"fixture stops before launch"},409)
        elif path == "/containers/json":
            self.reply([])
        else:
            raise AssertionError(path)

    def handle_api(self):
        try:
            self.request_api()
        except Exception as error:
            errors.append(repr(error))
            self.reply({"message":"unexpected fixture request"},500)

    do_GET = do_POST = do_HEAD = handle_api


with tempfile.TemporaryDirectory(prefix="xt-engine-",dir="/tmp") as tmp:
    root = Path(tmp).resolve()
    socket = root / "engine.sock"
    config = root / "targets.toml"
    example = (project / "examples/container/managed.toml").read_text()
    config.write_text(example.replace('"/usr/bin/docker"', json.dumps(client))
                      .replace('"/var/run/docker.sock"', json.dumps(str(socket))))
    env = dict(HOME=str(root),XT_CONFIG=str(config),XT_STATE_DIR=str(root / "state"),
               PATH="/usr/bin:/bin",DOCKER_HOST="unix:///nonexistent")
    with socketserver.UnixStreamServer(str(socket),Fixture) as server:
        thread = threading.Thread(target=server.serve_forever,daemon=True)
        thread.start()
        try:
            for attempt in range(2):
                run = subprocess.run([xt,"run","-t","guest","--timeout","20s","--no-source","--workspace","trial","--","true"],
                                     env=env,cwd=root,capture_output=True,stdin=subprocess.DEVNULL,timeout=35)
                assert not errors, (errors,requests)
                assert run.returncode == 125, (run, requests)
                paths = [p for p,_ in requests]
                assert paths.count("/images/create") == 1, (requests,run.stderr)
                assert "/images/" + reference + "/json" in paths
                assert "/images/" + image + "/json" in paths
                assert paths.count("/containers/create") == attempt + 1, (requests,run.stderr)
                assert repository.encode() not in run.stderr
            print("Docker CLI requested one pinned pull, checked manifest and ID, then attempted two offline creates by ID.")
        finally:
            server.shutdown()
            thread.join()
