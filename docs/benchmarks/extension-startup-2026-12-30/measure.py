#!/usr/bin/env python3
"""Compare how long two octet builds take to start one minimal Python extension.

Pass a prebuilt octet and the source tree it was built from for each side. Every
launch gets its extension from that tree's SDK, a disposable home and a provider
on this machine that answers "ok"; nothing leaves the machine. The builds take
turns, and the first launch of each is left out.
"""

import argparse
import hashlib
import http.server
import json
import os
from pathlib import Path
import platform
import re
import statistics
import subprocess
import tempfile
import threading
import time

LINE = re.compile(r"octet-startup: ([\w.]+)(?::minimal)? elapsed=(\d+)us")
MANIFEST = """name = "minimal"
version = "0.1.0"
api_version = "0.4"
[entrypoint]
command = "minimal.py"
[contributes]
tools = ["hello"]
"""
# octet forwards these lines like its own; the clock is the same for all three.
EXTENSION = """#!/usr/bin/env python3
import sys, time
def mark(step): sys.stderr.write(f"octet-startup: fixture.{step} elapsed={time.time_ns() // 1000}us\\n"); sys.stderr.flush()
mark("begin")
sys.path.insert(0, SDK)
from octet_extension import Extension
mark("imported")
extension = Extension()
@extension.tool(name="hello", description="Say hello")
def hello(arguments): return "hello"
mark("registered")
extension.run()
"""


class Provider(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length", 0)))
        chunk = {"id": "a", "choices": [{"delta": {"content": "ok"}, "finish_reason": "stop"}]}
        body = f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode()
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


def prepare(root, tree, port):
    for directory in ("home/.octet/credentials", "workspace", "extensions/minimal"):
        (root / directory).mkdir(parents=True)
    credential = root / "home/.octet/credentials/custom.json"
    credential.write_text(json.dumps({
        "base_url": f"http://127.0.0.1:{port}/v1/", "api_key": "", "api_name": "probe",
        "headers": [], "auto_discover": False,
        "models": [{"api_name": "probe", "context_window": 32768}],
    }))
    credential.chmod(0o600)
    (root / "extensions/minimal/extension.toml").write_text(MANIFEST)
    script = root / "extensions/minimal/minimal.py"
    script.write_text(EXTENSION.replace("SDK)", f"{str(tree / 'sdk/python')!r})"))
    script.chmod(0o700)


def launch(binary, root, path):
    begun = time.perf_counter_ns()
    result = subprocess.run(
        [binary, "--offline", "--no-context-files", "--color", "never", "--model", "custom/probe",
         "--tools", "read", "--workspace", root / "workspace", "--extension-dir", root / "extensions",
         "--enable-extension", "minimal", "--trust-extension", "minimal", "--print", "go"],
        cwd=root / "workspace", stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=30,
        env={"HOME": str(root / "home"), "PATH": path, "TERM": "dumb", "LANG": "C.UTF-8", "OCTET_STARTUP_TRACE": "1"},
    )
    wall = (time.perf_counter_ns() - begun) / 1e6
    if result.returncode or result.stdout.strip() != "ok":
        raise RuntimeError(f"exit {result.returncode}: {result.stderr[-2000:]}")
    at = {step: int(us) / 1000 for step, us in LINE.findall(result.stderr)}
    total = at["extensions.handshake.ready"] - at["extensions.handshake.begin"]
    spawned, answered = at["extensions.process.spawn"], at["extensions.process.initialize"]
    imported = at["fixture.imported"] - at["fixture.begin"]
    registered = at["fixture.registered"] - at["fixture.imported"]
    return {
        "check Python and launch": spawned,
        "interpreter start and handshake": answered - spawned - imported - registered,
        "SDK import": imported,
        "the extension's own registrations": registered,
        "octet's work around it": total - answered,
        "extension ready": total,
        "whole octet run": wall,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for side in ("before", "after"):
        parser.add_argument(f"--{side}", nargs=2, type=Path, required=True, metavar=("OCTET", "TREE"))
    parser.add_argument("--python", type=Path, required=True, help="folder with the python3 to use")
    parser.add_argument("--runs", type=int, default=30)
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    path = f"{args.python.resolve()}:/usr/bin:/bin"
    python = subprocess.run([args.python / "python3", "-V"], capture_output=True, text=True).stdout.strip()
    sides = {side: [part.resolve() for part in getattr(args, side)] for side in ("before", "after")}
    records = {side: [] for side in sides}
    with tempfile.TemporaryDirectory() as directory:
        for side, (_, tree) in sides.items():
            prepare(Path(directory).resolve() / side, tree, server.server_port)
        for run in range(args.runs + 1):
            for side in sorted(sides, reverse=run % 2 == 0):
                record = launch(sides[side][0], Path(directory).resolve() / side, path)
                if run:
                    records[side].append(record)
    print(f"{python}, {platform.platform()}, {args.runs} runs each, load {os.getloadavg()[0]:.1f}")
    print(f"{'median (min to max), ms':36}{'before':>24}{'after':>24}")
    for phase in records["before"][0]:
        cells = []
        for side in sides:
            values = [record[phase] for record in records[side]]
            cells.append(f"{statistics.median(values):.1f} ({min(values):.1f} to {max(values):.1f})")
        print(f"{phase:36}{cells[0]:>24}{cells[1]:>24}")
    if args.json:
        args.json.write_text(json.dumps({
            "python": python, "platform": platform.platform(),
            "octet_sha256": {side: hashlib.sha256(binary.read_bytes()).hexdigest() for side, (binary, _) in sides.items()},
            "milliseconds": {side: [{k: round(v, 3) for k, v in r.items()} for r in records[side]] for side in sides},
        }, indent=1) + "\n")


if __name__ == "__main__":
    main()
