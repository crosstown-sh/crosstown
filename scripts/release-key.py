"""One Ed25519 release key signs the update feeds and the release's SHA256SUMS.

The key is the 32-byte seed that `xt update publish` reads. This script signs
SHA256SUMS twice with it so a stock system can check the list without running
anything from the release:

  SHA256SUMS.sig     raw Ed25519 over DOMAIN + SHA256SUMS, for OpenSSL 3
  SHA256SUMS.sshsig  an SSH signature in namespace NAMESPACE, for ssh-keygen -Y verify

Signing uses the openssl command (OpenSSL 3 or later). Python has no Ed25519.

  python3 scripts/release-key.py public SEED          print the key in all three pinned forms
  python3 scripts/release-key.py sign SEED DIR        write DIR/SHA256SUMS.sig and .sshsig
  python3 scripts/release-key.py verify KEY DIR       check both signatures with openssl and ssh-keygen
  python3 scripts/release-key.py pin KEY INSTALL_SH   write the key's three forms into the install script
  python3 scripts/release-key.py pinned INSTALL_SH    print the key pinned in the install script
"""
import base64
import hashlib
import re
import shutil
import struct
import subprocess
import sys
import tempfile
from pathlib import Path

# Never sign SHA256SUMS bytes alone: the prefix keeps these signatures apart
# from update manifests ("crosstown/release/v1\0"), which use the same key.
DOMAIN = b"crosstown/sha256sums/v1\0"
NAMESPACE = "crosstown-release"
PRINCIPAL = "release@crosstown.sh"
PKCS8 = bytes.fromhex("302e020100300506032b657004220420")
SPKI = bytes.fromhex("302a300506032b6570032100")
UNSET = "UNSET"
LINE = re.compile(r"[0-9a-f]{64}  [A-Za-z0-9][A-Za-z0-9._-]*")


def string(data):
    return struct.pack(">I", len(data)) + data


def read_seed(path):
    seed = Path(path).read_bytes()
    if len(seed) != 32:
        raise SystemExit("expected exactly 32 seed bytes in " + str(path))
    return seed


def openssl():
    tool = shutil.which("openssl")
    version = subprocess.run([tool, "version"], capture_output=True, text=True).stdout if tool else ""
    match = re.match(r"OpenSSL (\d+)\.", version)
    if not match or int(match.group(1)) < 3:
        raise SystemExit("signing needs OpenSSL 3 or later on PATH, found: " + (version.strip() or "none"))
    return tool


def private_pem(seed):
    body = base64.encodebytes(PKCS8 + seed).decode().replace("\n", "")
    return f"-----BEGIN PRIVATE KEY-----\n{body}\n-----END PRIVATE KEY-----\n".encode()


def sign_raw(seed, message):
    # The private key goes through a pipe, never to a file.
    with tempfile.TemporaryDirectory() as tmp:
        data = Path(tmp) / "message"
        data.write_bytes(message)
        out = subprocess.run([openssl(), "pkeyutl", "-sign", "-rawin", "-inkey", "/dev/stdin", "-in", str(data)],
                             input=private_pem(seed), capture_output=True, check=True).stdout
    if len(out) != 64:
        raise SystemExit("unexpected Ed25519 signature length")
    return out


def public_key(seed):
    pem = subprocess.run([openssl(), "pkey", "-in", "/dev/stdin", "-pubout", "-outform", "DER"],
                         input=private_pem(seed), capture_output=True, check=True).stdout
    if len(pem) != 44 or not pem.startswith(SPKI):
        raise SystemExit("unexpected Ed25519 public key")
    return pem[len(SPKI):]


def forms(key):
    """The pinned hex key for xt, the OpenSSH key and the SPKI body for OpenSSL."""
    blob = string(b"ssh-ed25519") + string(key)
    return {
        "hex": key.hex(),
        "ssh": "ssh-ed25519 " + base64.b64encode(blob).decode(),
        "pem": base64.b64encode(SPKI + key).decode(),
    }


def parse_key(text):
    if not re.fullmatch("[0-9a-f]{64}", text):
        raise SystemExit("expected the public key as 64 lowercase hexadecimal characters")
    return bytes.fromhex(text)


def check_sums(data):
    lines = data.decode("ascii").splitlines()
    if not lines or data[-1:] != b"\n" or any(not LINE.fullmatch(line) for line in lines):
        raise SystemExit("SHA256SUMS must hold only 'DIGEST  NAME' lines")


def sshsig(seed, key, message):
    signed = b"SSHSIG" + string(NAMESPACE.encode()) + string(b"") + string(b"sha512") + \
        string(hashlib.sha512(message).digest())
    signature = string(b"ssh-ed25519") + string(sign_raw(seed, signed))
    blob = b"SSHSIG" + struct.pack(">I", 1) + string(string(b"ssh-ed25519") + string(key)) + \
        string(NAMESPACE.encode()) + string(b"") + string(b"sha512") + string(signature)
    text = base64.b64encode(blob).decode()
    lines = [text[i:i + 70] for i in range(0, len(text), 70)]
    return ("-----BEGIN SSH SIGNATURE-----\n" + "\n".join(lines) + "\n-----END SSH SIGNATURE-----\n").encode()


def sign(seed_path, folder):
    seed = read_seed(seed_path)
    key = public_key(seed)
    sums = Path(folder) / "SHA256SUMS"
    data = sums.read_bytes()
    check_sums(data)
    for name, body in (("SHA256SUMS.sig", sign_raw(seed, DOMAIN + data)), ("SHA256SUMS.sshsig", sshsig(seed, key, data))):
        with (Path(folder) / name).open("xb") as stream:
            stream.write(body)
    print(forms(key)["hex"])


def verify(key_hex, folder):
    key = parse_key(key_hex)
    folder = Path(folder)
    data = (folder / "SHA256SUMS").read_bytes()
    check_sums(data)
    pinned = forms(key)
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        (tmp / "key.pem").write_text(f"-----BEGIN PUBLIC KEY-----\n{pinned['pem']}\n-----END PUBLIC KEY-----\n")
        (tmp / "message").write_bytes(DOMAIN + data)
        subprocess.run([openssl(), "pkeyutl", "-verify", "-pubin", "-inkey", tmp / "key.pem", "-rawin",
                        "-in", tmp / "message", "-sigfile", folder / "SHA256SUMS.sig"], check=True)
        (tmp / "allowed").write_text(f'{PRINCIPAL} namespaces="{NAMESPACE}" {pinned["ssh"]}\n')
        with (folder / "SHA256SUMS").open("rb") as stdin:
            subprocess.run(["ssh-keygen", "-Y", "verify", "-f", tmp / "allowed", "-I", PRINCIPAL, "-n", NAMESPACE,
                            "-s", folder / "SHA256SUMS.sshsig"], stdin=stdin, check=True)


ASSIGN = re.compile(r"^(release_key|release_ssh_key|release_pem_key)='([^']*)'$", re.M)


def pinned(script):
    values = dict(ASSIGN.findall(Path(script).read_text()))
    if set(values) != {"release_key", "release_ssh_key", "release_pem_key"}:
        raise SystemExit("expected release_key, release_ssh_key and release_pem_key in " + str(script))
    if set(values.values()) == {UNSET}:
        return None
    expected = forms(parse_key(values["release_key"]))
    if values != {"release_key": expected["hex"], "release_ssh_key": expected["ssh"], "release_pem_key": expected["pem"]}:
        raise SystemExit("the three pinned key forms in " + str(script) + " disagree")
    return expected["hex"]


def pin(key_hex, script):
    value = forms(parse_key(key_hex))
    path = Path(script)
    text = path.read_text()
    names = {"release_key": value["hex"], "release_ssh_key": value["ssh"], "release_pem_key": value["pem"]}
    text, count = ASSIGN.subn(lambda m: f"{m.group(1)}='{names[m.group(1)]}'", text)
    if count != 3:
        raise SystemExit("expected exactly three key assignments in " + str(script))
    path.write_text(text)
    pinned(script)


def main(argv):
    command, args = (argv[0], argv[1:]) if argv else ("", [])
    if command == "public" and len(args) == 1:
        for name, value in forms(public_key(read_seed(args[0]))).items():
            print(f"{name} {value}")
    elif command == "sign" and len(args) == 2:
        sign(*args)
    elif command == "verify" and len(args) == 2:
        verify(*args)
    elif command == "pin" and len(args) == 2:
        pin(*args)
    elif command == "pinned" and len(args) == 1:
        print(pinned(args[0]) or UNSET)
    else:
        raise SystemExit(__doc__)


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except subprocess.CalledProcessError as err:
        raise SystemExit(f"{Path(str(err.cmd[0])).name} failed with exit status {err.returncode}") from None
