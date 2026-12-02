#!/usr/bin/env python3
"""Measure warm navigation in a dedicated 1440x900 X11 Zed window."""
import argparse
import ctypes as C
import json
from pathlib import Path
import re
import subprocess
import threading
import time

from measure import sample

CASES = (
    ("spring", "springboot/Application.java", "Application.java", "15:27", "Application.java", "12:25", 11),
    ("hibernate", "ConstraintViolationException.java", "ConstraintViolationException.java", "20:51",
     "JDBCException.java", "19:27", 13),
    ("commons", "DefaultExceptionContext.java", "DefaultExceptionContext.java", "42:58",
     "ExceptionContext.java", "36:34", 16),
)
NOW = time.monotonic


def symbol(library, name, args, result):
    function = getattr(library, name)
    function.argtypes, function.restype = args, result
    return function


class Keyboard:
    def __init__(self):
        x11 = C.CDLL("libX11.so.6")
        xtst = C.CDLL("libXtst.so.6")
        pointer, integer, unsigned, long = C.c_void_p, C.c_int, C.c_uint, C.c_ulong
        self.display = symbol(x11, "XOpenDisplay", [C.c_char_p], pointer)(None)
        if not self.display:
            raise RuntimeError("Cannot connect to DISPLAY")
        self.keysym = symbol(x11, "XStringToKeysym", [C.c_char_p], long)
        self.keycode = symbol(x11, "XKeysymToKeycode", [pointer, long], C.c_ubyte)
        self.fake = symbol(xtst, "XTestFakeKeyEvent", [pointer, unsigned, integer, long], integer)
        self.sync = symbol(x11, "XSync", [pointer, integer], integer)

    def chord(self, *keys):
        codes = [self.keycode(self.display, self.keysym(key.encode())) for key in keys]
        if not all(codes):
            raise ValueError(keys)
        for code in codes:
            self.fake(self.display, code, 1, 0)
        for code in reversed(codes):
            self.fake(self.display, code, 0, 0)
        self.sync(self.display, 0)

    def write(self, string):
        for char in string:
            if char.isupper() or char == ":":
                self.chord("Shift_L", "semicolon" if char == ":" else char.lower())
            else:
                self.chord({".": "period", "/": "slash"}.get(char, char))
            time.sleep(0.025)


def visible(window):
    title = subprocess.check_output(["xwininfo", "-id", window], text=True, timeout=2).splitlines()[1]
    screenshot = subprocess.check_output([
        "import", "-window", window, "-crop", "430x32+1010+868", "-resize", "200%", "png:-"
    ], timeout=2)
    status = subprocess.check_output(["tesseract", "stdin", "stdout", "--psm", "7"],
                                     input=screenshot, stderr=subprocess.DEVNULL, timeout=2).decode().strip()
    return title, status


def wait_for(window, file, location, selected=None, limit=8):
    start = NOW()
    last = None
    while NOW() - start < limit:
        last = visible(window)
        title, status = last
        row, column = map(int, location.split(":"))
        columns = (column, column + 1) if selected is None else (column,)
        at_position = any(re.search(rf"(?<!\d){row}\s*:\s*{col}(?!\d)", status) for col in columns)
        if (title.endswith(f'{file}"') and at_position
                and (selected is None or f"{selected} characters" in status)):
            return round(1000 * (NOW() - start), 1)
        time.sleep(0.04)
    raise RuntimeError(f"Expected {file}:{location} selection={selected}, observed {last!r}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pid", type=int)
    parser.add_argument("window")
    parser.add_argument("output", type=Path)
    parser.add_argument("--rounds", type=int, default=3, choices=range(1, 6))
    args = parser.parse_args()
    if not Path(f"/proc/{args.pid}/stat").exists():
        parser.error("Editor PID does not exist")
    title, _ = visible(args.window)
    if "complete, hibernate, commons" not in title:
        parser.error(f"Expected the three-root benchmark window, observed {title!r}")
    keys = Keyboard()
    rows, trace = [], []
    stop = threading.Event()
    started = NOW()

    def monitor():
        while not stop.is_set():
            trace.append({"seconds": round(NOW() - started, 3), **sample([args.pid])})
            stop.wait(0.1)

    worker = threading.Thread(target=monitor)
    worker.start()
    failure = None
    try:
        for round_number in range(1, args.rounds + 1):
            for name, query, source, source_at, target, target_at, length in CASES:
                keys.chord("Control_L", "p")
                time.sleep(0.6)
                keys.write(f"{query}:{source_at}")
                time.sleep(0.6)
                keys.chord("Return")
                wait_for(args.window, source, source_at)
                sent = NOW()
                keys.chord("F12")
                wait_for(args.window, target, target_at, length)
                rows.append({"round": round_number, "root": name, "observed_ms": round((NOW() - sent) * 1000, 1)})
    except (RuntimeError, subprocess.SubprocessError) as error:
        failure = str(error)
    finally:
        stop.set()
        worker.join()

    report = {"phase": "hot navigation with previously verified definitions in an open workspace",
              "observations": rows, "error": failure,
              "measured_seconds": round(NOW() - started, 3),
              "peak_rss_mib": max(row["rss_mib"] for row in trace),
              "observed_cpu_seconds": round(max(row["cpu_seconds"] for row in trace) - trace[0]["cpu_seconds"], 3),
              "resource_trace": trace}
    args.output.write_text(json.dumps(report, indent=2) + "\n")
    return 1 if failure else 0


if __name__ == "__main__":
    raise SystemExit(main())
