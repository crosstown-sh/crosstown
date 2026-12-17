"""Verify a staged Node package and an owner-registered system curl in isolated jobs."""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess as sp
import tempfile

project = Path(__file__).resolve().parents[1]
xt = Path(os.environ.get("XT_TEST_BINS", project / "target/standalone-check/release")).resolve() / "xt"
node = Path(os.environ.get("XT_TEST_NODE") or shutil.which("node")).resolve(strict=True)
version = sp.check_output([node, "--version"], env={"PATH":"/usr/bin:/bin"}, text=True).strip().removeprefix("v")
assert re.fullmatch(r"\d+\.\d+\.\d+", version)
with node.open("rb") as f:
    digest = hashlib.file_digest(f, "sha256").hexdigest()
with tempfile.TemporaryDirectory(prefix="xt-tools-") as tmp:
    root = Path(tmp).resolve()
    state = root / "state"
    repo = root / "repo"
    worker = root / "worker"
    config = root / "targets.toml"
    env = dict(HOME=str(root),PATH="/usr/bin:/bin",XT_CONFIG=str(config), XT_STATE_DIR=str(state),
               GIT_CONFIG_NOSYSTEM="1",TMPDIR=str(root))
    for folder in (repo, state, worker):
        folder.mkdir(mode=0o700)
    examples = project / "examples/toolchains"
    policy = ((examples / "toolchains.toml").read_text()
              .replace('"/opt/approved/node"', json.dumps(str(node)))
              .replace('"22.0.0"', json.dumps(version)).replace("0"*64,digest))
    # Only ask the system client to print its version, with an empty HOME.
    curl = Path("/usr/bin/curl")
    curl_version = None
    if curl.is_file() and not curl.is_symlink():
        curl_version = sp.check_output([curl, "--version"], env=env, cwd=repo, text=True).split()[1]
        assert re.fullmatch(r"\d+(?:\.\d+)+", curl_version)
        policy += f'\n[[probe]]\ntool="curl"\nexecutable="{curl}"\n'
    for folder in (state,worker):
        (folder / "toolchains.toml").write_text(policy)
    (worker / "queue.toml").write_text("slots=1\n")
    def call(*args,expected=0):
        result = sp.run(args,env=env,cwd=repo,stdin=sp.DEVNULL,capture_output=True,timeout=70)
        assert result.returncode==expected,(args,result.returncode,result.stderr[-1000:])
        return result.stdout
    call("git","init","-q")
    (repo / ".node-version").write_text(version)
    (repo / "test.js").write_text("process.stdout.write(JSON.stringify([process.versions.node, process.execPath, process.env.XT_TARGET]))")
    call("git","add","-A")
    call("git","-c","user.name=fixture","-c","user.email=xt@example.invalid","commit","-qm","fixture")
    add=[xt,"add","desktop","--from",examples / "target.toml","--json"]
    review = json.loads(call(*add,"--dry-run"))
    assert not review["written"] and review["targets"][0]["toolchains"] is True
    assert json.loads(call(*add))["written"]
    with config.open("a") as f:
        f.write(f"""
[targets.worker]
kind="ssh"
host="worker.invalid"
work_dir={json.dumps(str(worker))}
ssh=[{json.dumps(str(project / 'tests/fake-ssh'))}]
toolchains=true
worker_queue=true
auto=false
""")
    for name, base in [("desktop",state),("worker",worker)]:
        inventory=json.loads(call(xt,"targets","--probe",name))["software"]
        assert "node" not in inventory["tools"] and inventory["available"][0]["sha256"]==digest
        if curl_version:
            assert inventory["tools"]["curl"] == curl_version
            assert str(curl) not in json.dumps(inventory)
            cmd = [xt, "run", "-t", name, "--no-source", "--need", "tool:curl", "--need"]
            out = call(*cmd, f"curl=={curl_version}", "--", "curl", "--version")
            assert out.decode().split()[1] == curl_version
            call(*cmd, f"curl>{curl_version}", "--", "curl", "--version", expected=125)
            assert not (base/"toolchain-cache").exists()
            print(f"{name} measured curl {curl_version} and refused a higher bound without staging.", flush=True)
        cache=base/"toolchain-cache"/digest
        assert not cache.exists()
        for i in range(2):
            previous=set((state/"runs").glob("*"))
            out=call(xt,"run","-t",name,"--need","cap:toolchains","--","node","test.js")
            actual,path,target=json.loads(out)
            assert actual==version and target==name and Path(path).is_relative_to(base),out
            assert not Path(path).exists()
            current,=set((state/"runs").glob("*"))-previous
            signed=call(xt,"record",current.name)
            assert str(node).encode() not in signed
            record=json.loads(signed)["record"]
            assert record["usage"]["toolchains"]==record["placement"]["decision"]["toolchains"]==inventory["available"]
            (root/"signed.json").write_bytes(signed)
            call(xt,"verify",root/"signed.json")
            if i==0:
                identity=cache.stat().st_ino
            else:
                assert cache.stat().st_ino==identity
        print(f"{name} ran Node {version} twice, reused verified bytes, signed records and removed private installs.", flush=True)
    assert not (root / ".local").exists()
    assert not (repo / "node").exists()
