#!/usr/bin/env python3
"""Drive the real stdio LSP entry point, without installing an editor extension."""
import json
import os
from pathlib import Path
import queue
import subprocess
import sys
import tempfile
import threading
import time


class Client:
    def __init__(self, binary, roots, cache, log, on_start=lambda _:None):
        self.log = log.open("wb")
        self.process = subprocess.Popen([binary], stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, stderr=self.log,
                                        env={**os.environ, "JAVA_TREE_NAV_CACHE_DIR": str(cache)})
        on_start(self.process.pid)
        self.messages = queue.Queue()
        self.sequence = 0
        threading.Thread(target=self.read, daemon=True).start()
        capabilities = self.call("initialize", {
            "rootUri": roots[0].as_uri(),
            "workspaceFolders": [{"uri": root.as_uri(), "name": root.name} for root in roots],
            "capabilities": {}
        })["capabilities"]
        assert capabilities["positionEncoding"] == "utf-16"
        assert capabilities["definitionProvider"]
        assert not any(key in capabilities for key in ("completionProvider", "diagnosticProvider"))
        self.note("initialized", {})

    def read(self):
        stream = self.process.stdout
        try:
            while (line := stream.readline()):
                headers = {}
                while line.strip():
                    name, value = line.decode().split(":", 1)
                    headers[name.lower()] = value.strip()
                    line = stream.readline()
                self.messages.put(json.loads(stream.read(int(headers["content-length"]))))
        except Exception as error:
            self.messages.put(error)
        finally:
            self.messages.put(EOFError("LSP closed"))

    def send(self, method, params, **extra):
        data = json.dumps(dict(jsonrpc="2.0", method=method, params=params, **extra)).encode()
        self.process.stdin.write(f"Content-Length: {len(data)}\r\n\r\n".encode() + data)
        self.process.stdin.flush()

    def note(self, method, params):
        self.send(method, params)

    def call(self, method, params):
        self.sequence += 1
        self.send(method, params, id=self.sequence)
        deadline = time.monotonic() + 8
        while True:
            message = self.messages.get(timeout=max(0, deadline - time.monotonic()))
            if isinstance(message, Exception):
                raise message
            assert message.get("method") != "textDocument/publishDiagnostics"
            if message.get("id") == self.sequence:
                assert "error" not in message, message
                return message["result"]

    def open(self, path, text=None):
        self.note("textDocument/didOpen", {"textDocument": {
            "uri": path.as_uri(), "languageId": "java", "version": 1,
            "text": path.read_text(encoding="utf-8") if text is None else text,
        }})

    def definition(self, path, marker, line=None, source=None, offset=0):
        value = position(path, marker, line, source, offset)
        return self.call("textDocument/definition", {
            "textDocument": {"uri": path.as_uri()}, "position": value,
        })

    def close(self):
        try:
            self.call("shutdown", None)
            self.note("exit", None)
            self.process.wait(timeout=5)
        finally:
            if self.process.poll() is None:
                self.process.kill()
                self.process.wait()
            self.log.close()


def position(path, marker, line=None, source=None, offset=0):
    if source is None:
        source = path.read_text(encoding="utf-8")
    hits = [(index, text) for index, text in enumerate(source.splitlines())
            if marker in text and (line is None or line == index+1)]
    assert len(hits) == 1, (path, marker, hits)
    number, content = hits[0]
    start = content.index(marker) + offset
    return {"line": number, "character": len(content[:start].encode("utf-16-le")) // 2}


def expect(location, path, token, line):
    assert location is not None, (path, token, line)
    assert os.path.normcase(location["uri"]) == os.path.normcase(path.as_uri()), location
    start = position(path, token, line)
    assert location["range"] == {"start": start,
                                 "end": {**start, "character": start["character"] + len(token)}}, location


def eventually(probe, check, seconds=8):
    deadline = time.monotonic() + seconds
    while True:
        value = probe()
        try:
            check(value)
            return
        except AssertionError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(.08)


def write(path, contents):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(contents, encoding="utf-8")


def git(root, *arguments):
    return subprocess.run(["git", "-C", str(root), *arguments], check=True, capture_output=True)


def test(binary, base):
    root = base / "project with spaces"
    other = root / "second root"
    source, target = root / "consumer/Main.java", root / "lib/src/Service.java"
    other_target = other / "Service.java"
    initial = "package p; public class Service {\n public void run() {}\n public void pick(int n) {}\n public void pick(String n) {}\n}\n"
    program = """package client;
import p.Service;
class Main {
  void test(Service svc) {
    String label = "😀"; svc.run();
    svc.pick(1);
    Unknown missing = null; missing.run();
    Service value = svc;
    { int value = 0;
      value++;
    }
    value.run();
  }
  Service member;
  void fields() { this.member.run(); }
}
"""
    write(source, program)
    write(target, initial)
    write(other_target, initial)
    write(root / "other/Service.java", initial.replace("package p", "package q"))
    git(root, "init", "-q")
    git(root, "add", ".")
    git(root, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.test", "commit", "-qm", "base")
    original = git(root, "rev-parse", "HEAD").stdout.decode().strip()
    git(root, "switch", "-qc", "moved")
    write(target, "\n"+initial)
    git(root, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.test", "commit", "-qam", "shift")
    git(root, "checkout", "-q", "--detach", original)
    cache = base / "cache"
    client = Client(binary, [root, other], cache, base/"cold.stderr")
    probe=lambda:client.definition(source, "svc.run", 5, offset=4)
    try:
        client.open(source)
        eventually(probe, lambda result:expect(result,target,"run",2))
        expect(client.definition(source,"Service;",2),target,"Service",1)
        expect(client.definition(source,"member.run",15,offset=7),target,"run",2)
        expect(client.definition(source,"member.run",15),source,"member",14)
        expect(client.definition(source,"value++;",10),source,"value",9)
        expect(client.definition(source,"value.run",12),source,"value",8)
        assert client.definition(source,"pick(",6) is None
        assert client.definition(source,"missing.run",7,offset=8) is None

        overlay = program.replace("svc.run();", "svc.unknown();")
        client.note("textDocument/didChange", {"textDocument":{"uri":source.as_uri(),"version":2},
                    "contentChanges":[{"text":overlay}]})
        assert client.definition(source,"unknown(",5,source=overlay) is None
        client.note("textDocument/didClose",{"textDocument":{"uri":source.as_uri()}})
        expect(probe(),target,"run",2)

        write(target,"\n"+initial)
        client.note("textDocument/didSave",{"textDocument":{"uri":target.as_uri()}})
        eventually(probe, lambda result:expect(result,target,"run",3))
        # No editor notification: the target has never been opened in this client.
        write(target,"\n\n"+initial)
        eventually(probe, lambda result:expect(result,target,"run",4))
        renamed=target.with_name("Renamed.java")
        target.rename(renamed)
        eventually(probe,lambda result:expect(result,renamed,"run",4))
        renamed.unlink()
        eventually(probe, lambda result: expect_null(result))
        write(target,initial)
        eventually(probe,lambda result:expect(result,target,"run",2))
        duplicate=root/"second module/Service.java"
        write(duplicate,initial)
        eventually(lambda: any("second module/Service.java" in file.read_text(encoding="utf-8").replace("\\\\","/")
                                    for file in cache.rglob("*.json")),
                   lambda indexed: assert_true(indexed))
        assert probe() is None
        duplicate.unlink()
        eventually(probe,lambda result:expect(result,target,"run",2))

        git(root,"switch","-q","moved")
        eventually(probe,lambda result:expect(result,target,"run",3))
        git(root,"checkout","-q","--detach",original)
        eventually(probe,lambda result:expect(result,target,"run",2))
    finally:
        client.close()
    files=list(cache.rglob("*.json"))
    assert len(files)==2,files
    assert "cache: miss" in (base/"cold.stderr").read_text()
    # The server is stopped while tracked files change and an unopened target moves.
    git(root,"switch","-q","moved")
    offline_target=target.with_name("Offline Move.java")
    target.rename(offline_target)
    client=Client(binary,[root,other],cache,base/"warm.stderr")
    try:
        eventually(probe,lambda result:expect(result,offline_target,"run",3))
    finally:
        client.close()
    assert "cache: hit" in (base/"warm.stderr").read_text()
    offline_target.unlink()
    git(root,"checkout","-q","--detach",original)
    write(target,initial)
    for file in files:
        file.write_text("{garbage",encoding="utf-8")
    client=Client(binary,[root,other],cache,base/"corrupt.stderr")
    try:
        eventually(probe,lambda result:expect(result,target,"run",2))
    finally:
        client.close()
    assert "cache: miss" in (base/"corrupt.stderr").read_text()


def assert_true(value):
    assert value


def expect_null(result):
    assert result is None, result


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="java-tree-nav-") as directory:
        test(str(Path(sys.argv[1]).resolve()),Path(directory).resolve())
    print("stdio LSP, UTF-16, scope, ambiguity, overlay, index changes, branch switch, cache and root isolation passed")
