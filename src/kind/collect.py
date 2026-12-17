"""Embedded in the two CI job templates. No pip packages or credentials."""
import fnmatch
import hashlib
import json
import os
from pathlib import Path
import stat
import sys
import xml.etree.ElementTree as ET
from zipfile import ZipFile


def require(ok, message):
    if not ok:
        raise ValueError(message)


def find(pattern):
    parts = pattern.split("/")
    require(len(parts) <= 64 and all(p.lower() not in ("", ".", "..", ".git", ".jj") for p in parts),
            "unsafe result pattern")
    results = set()
    visits = 0

    def visit(directory, index):
        nonlocal visits
        part = parts[index]
        last = index == len(parts) - 1
        if part == "**" and not last:
            visit(directory, index + 1)
        for item in directory.iterdir():
            visits += 1
            require(visits <= 250000 and len(item.parts) <= 64, "result scan limit exceeded")
            if item.name.lower() in (".git", ".jj") or (item.name.startswith(".") and not part.startswith(".")):
                continue
            if not fnmatch.fnmatchcase(item.name, part):
                continue
            mode = item.lstat().st_mode
            if stat.S_ISDIR(mode):
                if part == "**":
                    visit(item, index)
                elif not last:
                    visit(item, index + 1)
            elif last:
                require(stat.S_ISREG(mode), "unsafe result file")
                results.add(str(item))
                require(len(results) <= 128, "too many result files")
            elif stat.S_ISLNK(mode) and part != "**":
                raise ValueError("unsafe result directory")

    visit(Path("."), 0)
    return sorted(results)


def open_file(path):
    directory = os.open(".", os.O_DIRECTORY | os.O_RDONLY)
    try:
        parts = path.split("/")
        for part in parts[:-1]:
            child = os.open(part, os.O_DIRECTORY | os.O_NOFOLLOW | os.O_RDONLY, dir_fd=directory)
            os.close(directory)
            directory = child
        fd = os.open(parts[-1], os.O_NOFOLLOW | os.O_NONBLOCK | os.O_RDONLY, dir_fd=directory)
        stream = os.fdopen(fd, "rb")
        require(stat.S_ISREG(os.fstat(fd).st_mode), "expected regular file")
        return stream
    finally:
        os.close(directory)


def line(value):
    first = next((s.strip() for s in value.splitlines() if s.strip()), "")
    return "".join(c for c in first if c.isprintable())[:1024]


def tag(element):
    return element.tag.split("}")[-1]


def junit(spec):
    files = set()
    for pattern in spec["junit"] + spec["defaults"]:
        matches = find(pattern)
        require(matches or pattern not in spec["junit"], "no JUnit files match " + pattern)
        files.update(matches)
        require(len(files) <= 128, "too many JUnit files")
    if not files:
        require(not spec["fail_on_test_failures"], "no JUnit reports for --fail-on-test-failures")
        return None
    summary = dict(tests=0, failures=0, errors=0, skipped=0, failed=[])
    budget = 32 * 1048576

    def visit(node, suite=None, depth=0):
        require(depth <= 128, "JUnit nesting too deep")
        if tag(node) == "testsuite":
            suite = line(node.get("name", ""))
        if tag(node) == "testcase":
            require(suite is not None, "invalid test case")
            summary["tests"] += 1
            for child in node:
                kind = tag(child)
                if kind == "skipped":
                    summary["skipped"] += 1
                    break
                if kind in ("failure", "error"):
                    summary[kind + "s"] += 1
                    message = line(child.get("message", "")) or line("".join(child.itertext()))
                    summary["failed"].append(dict(name=line(node.get("name", "")), suite=suite,
                                                  message=message, kind=kind))
                    require(len(summary["failed"]) <= 10000, "too many failure details")
                    break
            return
        for child in node:
            visit(child, suite, depth + 1)

    for name in sorted(files):
        with open_file(name) as stream:
            data = stream.read(budget + 1)
        budget -= len(data)
        require(budget >= 0, "JUnit reports exceed 32 MiB")
        xml = data.decode("utf-8-sig")
        require("<!DOCTYPE" not in xml and "\0" not in xml, "invalid JUnit document")
        root = ET.fromstring(xml)
        require(tag(root) in ("testsuites", "testsuite"), "expected a JUnit root")
        visit(root)
        require(len(json.dumps(summary)) <= 4 * 1048576, "JUnit summary too large")
    return summary


def plan(spec):
    seen = set()
    budget = 128 * 1048576
    inputs = []
    for request in spec["artifacts"]:
        name = request["name"]
        matches = find(request["pattern"])
        require(matches, "missing artifact " + name)
        for path in matches:
            if (name, path) in seen:
                continue
            seen.add((name, path))
            require(len(seen) <= 128, "too many artifacts")
            stream = open_file(path)
            size = os.fstat(stream.fileno()).st_size
            budget -= size
            require(budget >= 0, "artifacts exceed 128 MiB")
            inputs.append((name, path, size, stream))
    return inputs


spec = json.loads(sys.argv[1])
report = dict(version=1, run=sys.argv[2], command_exit=int(sys.argv[3]), summary=None, artifacts=[], errors=[])
try:
    report["summary"] = junit(spec)
except Exception as err:
    report["errors"].append("JUnit collection failed: " + str(err)[:1024])
try:
    inputs = plan(spec)
except Exception as err:
    report["errors"].append("artifact collection failed: " + str(err)[:1024])
    inputs = []
with ZipFile(sys.argv[4], "x") as archive:
    for name, path, size, stream in inputs:
        digest = hashlib.sha256()
        remaining = size
        with stream, archive.open("artifacts/" + name + "/" + path, "w") as output:
            while True:
                block = stream.read(65536)
                if not block:
                    break
                remaining -= len(block)
                require(remaining >= 0, "artifact grew")
                digest.update(block)
                output.write(block)
            require(not remaining, "artifact shrank")
        report["artifacts"].append(dict(name=name, path=path, bytes=size, sha256=digest.hexdigest()))
    manifest = json.dumps(report, ensure_ascii=False).encode("utf-8")
    require(len(manifest) <= 4 * 1048576, "result manifest too large")
    archive.writestr("report.json", manifest)
