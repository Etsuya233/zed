#!/usr/bin/env python3
"""Linux stdio-LSP test. Each root gets one server process group."""
import argparse
import concurrent.futures
import json
import os
from pathlib import Path
import queue
import signal
import subprocess
import threading
import time

from measure import sample

NOW = time.monotonic


def position(path, needle, line_hint=None):
    lines = path.read_text().splitlines()
    candidates = [(number, line) for number, line in enumerate(lines)
                  if needle in line and (line_hint is None or number == line_hint - 1)]
    if len(candidates) != 1:
        raise ValueError(f"{path}: expected one match for {needle!r}, got {len(candidates)}")
    number, line = candidates[0]
    start = len(line[:line.index(needle)].encode("utf-16-le")) // 2
    return {"line": number, "character": start}


def document(path, token, line=None):
    return {"textDocument": {"uri": path.as_uri()}, "position": position(path, token, line)}


def matches(result, path, declaration, token):
    if not result:
        return False
    start = position(path, declaration)
    start["character"] += declaration.index(token)
    expected = (start["line"], start["character"])
    for item in result if isinstance(result, list) else [result]:
        if item.get("targetUri", item.get("uri")) != path.as_uri():
            continue
        span = item.get("targetSelectionRange", item.get("selectionRange", item.get("range")))
        left, right = ((span[key]["line"], span[key]["character"]) for key in ("start", "end"))
        if left <= expected < right:
            return True
    return False


class Client:
    def __init__(self, command, root, logs, settings):
        self.settings = settings
        self.log = logs.open("wb")
        self.process = subprocess.Popen(command, cwd=root, stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, stderr=self.log,
                                        start_new_session=True)
        self.messages = queue.Queue()
        self.diagnostics = 0
        self.request_id = 0
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        stream = self.process.stdout
        try:
            while True:
                headers = {}
                while (line := stream.readline()).strip():
                    key, value = line.decode().split(":", 1)
                    headers[key.lower()] = value.strip()
                if not line:
                    break
                self.messages.put(json.loads(stream.read(int(headers["content-length"]))))
        except (ValueError, KeyError, OSError) as error:
            self.messages.put(error)
        finally:
            self.messages.put(EOFError("LSP stdout closed"))

    def send(self, **message):
        data = json.dumps({"jsonrpc": "2.0", **message}).encode()
        self.process.stdin.write(f"Content-Length: {len(data)}\r\n\r\n".encode() + data)
        self.process.stdin.flush()

    def request(self, method, params, limit):
        self.request_id += 1
        self.send(id=self.request_id, method=method, params=params)
        deadline = NOW() + limit
        while True:
            try:
                reply = self.messages.get(timeout=max(0, deadline - NOW()))
            except queue.Empty:
                raise TimeoutError(method) from None
            if isinstance(reply, Exception):
                raise reply
            if "method" in reply:
                name = reply["method"]
                if name == "textDocument/publishDiagnostics":
                    self.diagnostics += 1
                if "id" in reply:
                    if name == "workspace/configuration":
                        result = []
                        for item in reply.get("params", {}).get("items", []):
                            section = item.get("section")
                            value = self.settings
                            if section:
                                for part in section.split("."):
                                    value = value.get(part, {}) if isinstance(value, dict) else {}
                            result.append(value)
                    else:
                        result = None
                    self.send(id=reply["id"], result=result)
            elif reply.get("id") == self.request_id:
                if reply.get("error"):
                    raise RuntimeError(f"{method}: {reply['error']}")
                return reply.get("result")
            if NOW() >= deadline:
                raise TimeoutError(method)

    def close(self):
        cpu = None
        for attempt in range(40):
            pid, status, usage = os.wait4(self.process.pid, os.WNOHANG)
            if pid:
                self.process.returncode = os.waitstatus_to_exitcode(status)
                cpu = usage.ru_utime + usage.ru_stime
                break
            if attempt == 10:
                self.signal(signal.SIGTERM)
            if attempt == 30:
                self.signal(signal.SIGKILL)
            time.sleep(0.1)
        self.signal(signal.SIGKILL)
        self.process.stdin.close()
        self.process.stdout.close()
        self.log.close()
        return cpu

    def signal(self, signum):
        try:
            os.killpg(self.process.pid, signum)
        except ProcessLookupError:
            pass


def cases(projects):
    spring = projects / "spring/complete"
    boot = spring / "src/main/java/com/example/springboot/Application.java"
    hibernate = projects / "hibernate"
    hibernate_java = hibernate / "hibernate-core/src/main/java/org/hibernate"
    jdbc = hibernate_java / "JDBCException.java"
    constraint = hibernate_java / "exception/ConstraintViolationException.java"
    commons = projects / "commons"
    exception = commons / "src/main/java/org/apache/commons/lang3/exception"
    context = exception / "ExceptionContext.java"
    default = exception / "DefaultExceptionContext.java"
    return [
        ("spring", spring, boot, "Application.class", 15, boot, "class Application", "Application", None),
        ("hibernate", hibernate, constraint, "extends JDBCException", 20, jdbc,
         "class JDBCException", "JDBCException", ("hierarchy", constraint, "class ConstraintViolationException",
                                                 "ConstraintViolationException")),
        ("commons", commons, default, "implements ExceptionContext", 42, context,
         "interface ExceptionContext", "ExceptionContext", ("implementation", default,
                                                             "class DefaultExceptionContext",
                                                             "DefaultExceptionContext")),
    ]


def synthetic_cases(logs):
    root = logs / "synthetic"
    source = root / "src/main/java"
    main = source / "example" / "Calls.java"
    good = source / "right" / "Same.java"
    decoy = source / "wrong" / "Same.java"
    for path, text in (
        (main, """package example;
import right.Same;
public class Calls {
    void use() {
        Same value = new Same();
        value.pick("word");
    }
}
"""),
        (good, """package right;
public class Same {
    public void pick(int value) {}
    public void pick(String value) {}
}
"""),
        (decoy, """package wrong;
public class Same {
    public void pick(String value) {}
}
"""),
    ):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
    return [
        ("same_name", root, main, "Same value", 5, good, "class Same", "Same", None),
        ("overload", root, main, 'pick("word")', 6, good, "void pick(String", "pick", None),
    ]


def exercise(client, case, start, opened, backend, budget):
    name, root, source, reference, line, target, declaration, token, extra = case
    root_uri = root.as_uri()
    outcome = {}
    try:
        result = client.request("initialize", {
            "processId": os.getpid(), "rootUri": root_uri,
            "workspaceFolders": [{"uri": root_uri, "name": name}],
            "capabilities": {"workspace": {"configuration": True, "workspaceFolders": True}},
            "initializationOptions": {"settings": client.settings} if backend == "jdtls" else None,
        }, min(60, budget))
        capabilities = result["capabilities"]
        if backend == "jls":
            outcome["navigation_only"] = (
                capabilities.get("definitionProvider") is True
                and not capabilities.get("completionProvider")
                and not capabilities.get("diagnosticProvider")
            )
        client.send(method="initialized", params={})
        for path in dict.fromkeys((source, target)):
            client.send(method="textDocument/didOpen", params={"textDocument": {
                "uri": path.as_uri(), "languageId": "java", "version": 1,
                "text": path.read_text(),
            }})
        opened.wait(timeout=max(1, budget - (NOW() - start)))
        params = document(source, reference, line)
        params["position"]["character"] += reference.index(token)
        deadline = start + budget
        while NOW() < deadline:
            request_start = NOW()
            try:
                response = client.request("textDocument/definition", params, min(30, deadline - NOW()))
            except TimeoutError:
                if backend != "jdtls":
                    raise
                client.send(method="$/cancelRequest", params={"id": client.request_id})
                outcome["definition_timeouts"] = outcome.get("definition_timeouts", 0) + 1
                continue
            if matches(response, target, declaration, token):
                outcome["first_correct_seconds"] = round(NOW() - start, 3)
                outcome["first_correct_request_ms"] = round((NOW() - request_start) * 1000, 1)
                break
            outcome["last_wrong_definition"] = response
            if backend == "jls":
                return outcome
            time.sleep(2)
        if "first_correct_seconds" not in outcome:
            outcome["error"] = "No correct definition before deadline"
            return outcome
        repeats = []
        for _ in range(3):
            request_start = NOW()
            response = client.request("textDocument/definition", params, 30)
            repeats.append(round((NOW() - request_start) * 1000, 1)
                           if matches(response, target, declaration, token) else None)
        outcome["repeat_correct_ms"] = repeats
        if extra:
            kind, expected, expected_decl, expected_token = extra
            request_start = NOW()
            extra_params = document(target, declaration)
            extra_params["position"]["character"] += declaration.index(token)
            if kind == "implementation":
                response = client.request("textDocument/implementation", extra_params, 30)
            else:
                items = client.request("textDocument/prepareTypeHierarchy", extra_params, 30)
                response = (client.request("typeHierarchy/subtypes", {"item": items[0]}, 30)
                            if items else None)
            outcome[kind] = {"correct": matches(response, expected, expected_decl, expected_token),
                             "ms": round((NOW() - request_start) * 1000, 1)}
    except (RuntimeError, EOFError, TimeoutError, threading.BrokenBarrierError, ValueError, OSError) as error:
        outcome["error"] = str(error) or type(error).__name__
        opened.abort()
    return outcome


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--synthetic", action="store_true")
    parser.add_argument("--startup-limit", type=int, default=180, metavar="SECONDS")
    parser.add_argument("--root-settings", type=Path, help="JSON object with settings keyed by root name")
    parser.add_argument("--trace", type=Path, help="Write one-second RSS and cumulative CPU samples")
    parser.add_argument("--gradle-home", type=Path, help="Include Gradle daemon PIDs from a fresh dedicated Gradle home")
    parser.add_argument("backend", choices=["jls", "jdtls"])
    parser.add_argument("projects", type=Path)
    parser.add_argument("logs", type=Path)
    parser.add_argument("command", nargs=argparse.REMAINDER, help="absolute executable path and arguments")
    args = parser.parse_args()
    if not 30 <= args.startup_limit <= 600:
        parser.error("--startup-limit must be between 30 and 600 seconds")
    if not args.command or not Path(args.command[0]).is_absolute():
        parser.error("supply an absolute command path")
    args.logs.mkdir(parents=True, exist_ok=True)
    test_cases = synthetic_cases(args.logs.resolve()) if args.synthetic else cases(args.projects.resolve())
    start = NOW()
    clients = {}
    samples, trace = [], []
    settings = json.loads(args.root_settings.read_text()) if args.root_settings else {}
    stop = threading.Event()

    def monitor():
        next_trace = 0
        max_cpu = 0
        while not stop.is_set():
            groups = [client.process.pid for client in clients.values()]
            if args.gradle_home:
                groups += [int(path.name.split("-")[1].split(".")[0])
                           for path in args.gradle_home.glob("daemon/*/daemon-*.out.log")]
            observed = sample(groups, groups=True, extra_roots=groups)
            max_cpu = max(max_cpu, observed["cpu_seconds"])
            samples.append(observed["rss_mib"])
            elapsed = NOW() - start
            if elapsed >= next_trace:
                trace.append({"seconds": round(elapsed, 3), **observed,
                              "cpu_high_water_seconds": max_cpu})
                next_trace = elapsed + 1
            stop.wait(0.1)

    worker = None
    idle_samples = []
    outcome = {}
    cpu = {}
    try:
        for name, root, *_ in test_cases:
            command = [arg.replace("{root}", str(root)).replace("{name}", name)
                       for arg in args.command]
            clients[name] = Client(command, root, args.logs / f"{name}.stderr", settings.get(name, {}))
        worker = threading.Thread(target=monitor)
        worker.start()
        with concurrent.futures.ThreadPoolExecutor(max_workers=len(clients)) as executor:
            opened = threading.Barrier(len(clients))
            requests = {case[0]: executor.submit(exercise, clients[case[0]], case, start, opened, args.backend, args.startup_limit)
                        for case in test_cases}
            outcome = {name: task.result() for name, task in requests.items()}
            qualified = all("first_correct_seconds" in result for result in outcome.values())
            if qualified:
                time.sleep(20)
                idle_start = len(samples)
                time.sleep(10)
                idle_samples = samples[idle_start:]
            shutdown = [executor.submit(client.request, "shutdown", None, 5)
                        for client in clients.values()]
            for client, task in zip(clients.values(), shutdown):
                try:
                    task.result()
                    client.send(method="exit")
                except (RuntimeError, EOFError, TimeoutError, OSError):
                    pass
    finally:
        if worker:
            stop.set()
            worker.join()
        for name, client in clients.items():
            cpu[name] = client.close()
    for name, result in outcome.items():
        result["diagnostic_notifications"] = clients[name].diagnostics
    report = {
        "roots": outcome,
        "all_roots_ready_seconds": max(r["first_correct_seconds"] for r in outcome.values()) if qualified else None,
        "observed_peak_rss_mib": round(max(samples, default=0), 1),
        "idle_rss_mib": round(sum(idle_samples) / len(idle_samples), 1)
                        if idle_samples else None,
        "cpu_seconds_by_root": cpu,
        "cumulative_cpu_seconds": round(sum(cpu.values()), 3) if all(x is not None for x in cpu.values()) else None,
    }
    if args.trace:
        args.trace.write_text(json.dumps(trace, indent=2) + "\n")
        report["trace_cpu_high_water_seconds"] = max((row["cpu_high_water_seconds"] for row in trace), default=0)
    print(json.dumps(report, indent=2))
    return 0 if qualified else 1


if __name__ == "__main__":
    raise SystemExit(main())
