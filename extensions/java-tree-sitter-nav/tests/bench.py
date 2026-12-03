#!/usr/bin/env python3
"""Three simultaneous native LSP processes. Linux /proc metrics, no GUI."""
import concurrent.futures
import json
import os
from pathlib import Path
import sys
import threading
import time

from smoke import Client, expect

NOW = time.monotonic


def cases(projects):
    spring = projects / "spring/complete"
    app = spring / "src/main/java/com/example/springboot/Application.java"
    hibernate = projects / "hibernate"
    jdbc = hibernate / "hibernate-core/src/main/java/org/hibernate/JDBCException.java"
    constraint = jdbc.parent / "exception/ConstraintViolationException.java"
    commons = projects / "commons"
    exceptions = commons / "src/main/java/org/apache/commons/lang3/exception"
    return [
        ("spring", spring, app, "Application.class", 15, app, "Application", 12),
        ("hibernate", hibernate, constraint, "JDBCException", 20, jdbc, "JDBCException", 19),
        ("commons", commons, exceptions/"DefaultExceptionContext.java", "implements ExceptionContext", 42,
         exceptions/"ExceptionContext.java", "ExceptionContext", 36),
    ]


def sample(pids):
    rss = cpu = 0
    for pid in pids:
        try:
            data = Path(f"/proc/{pid}/stat").read_text().rsplit(")",1)[1].split()
            rss += max(0,int(data[21]))
            cpu += sum(int(data[i]) for i in (11,12,13,14))
        except (OSError, ValueError, IndexError):
            pass
    return rss*os.sysconf("SC_PAGE_SIZE")/2**20,cpu/os.sysconf("SC_CLK_TCK")


def measure(binary, projects, output, cache):
    if not Path("/proc/self/stat").exists():
        raise RuntimeError("Resource sampler requires Linux /proc")
    output.mkdir(parents=True,exist_ok=True)
    clients={}
    pids={}
    stop=threading.Event()
    startup=[]
    idle=[]
    samples=startup
    start=NOW()
    observer=None
    barrier=threading.Barrier(3,timeout=12)

    def exercise(case):
        name,root,source,search,line,target,token,target_line=case
        client=Client(binary,[root],cache,output/f"{name}.stderr",lambda pid:pids.__setitem__(name,pid))
        clients[name]=client
        client.open(source)
        barrier.wait()
        deadline=start+20
        while True:
            try:
                expect(client.definition(source,search,line,offset=search.index(token)),target,token,target_line)
                elapsed=NOW()-start
                break
            except AssertionError:
                if NOW()>=deadline:
                    raise
                time.sleep(.025)
        repeat=[]
        for _ in range(9):
            sent=NOW()
            expect(client.definition(source,search,line,offset=search.index(token)),target,token,target_line)
            repeat.append(round((NOW()-sent)*1000,3))
        return {"first_correct_seconds":round(elapsed,3),"repeat_correct_ms":repeat}

    def monitor():
        while not stop.is_set():
            samples.append(sample(list(pids.values())))
            stop.wait(.025)

    try:
        observer=threading.Thread(target=monitor)
        observer.start()
        with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
            tasks={case[0]:pool.submit(exercise,case) for case in cases(projects)}
            results={}
            for name,task in tasks.items():
                try:
                    results[name]=task.result()
                except Exception as error:
                    results[name]={"error":repr(error)}
        qualified=all("first_correct_seconds" in result for result in results.values())
        if qualified:
            time.sleep(20)
            samples=idle
            time.sleep(10)
        history=startup+idle
        summary={
            "roots":results,
            "all_roots_ready_seconds":max(row["first_correct_seconds"] for row in results.values()) if qualified else None,
            "peak_rss_mib":round(max(row[0] for row in history),2),
            "idle_rss_mib":round(sum(row[0] for row in idle)/len(idle),2) if idle else None,
            "cumulative_cpu_seconds":round(max(row[1] for row in history),2),
        }
        print(json.dumps(summary,indent=2))
        return 0 if qualified else 1
    finally:
        stop.set()
        if observer:
            observer.join()
        for client in clients.values():
            client.close()


if __name__=="__main__":
    binary,projects,logs,cache=(Path(value).resolve() for value in sys.argv[1:])
    raise SystemExit(measure(str(binary),projects,logs,cache))
