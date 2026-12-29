#!/usr/bin/env python3
"""Run official extension bundles against an octet of another version.

Each bundle runs in its own scratch home with a loopback provider. The check
passes when the bundle's tools reach the model and one call through it returns
a result. No credentials, network or installed octet home are used.

    scripts/check-bundle-compat.py --octet PATH --bundles DIR [--assume-range] [--codemode PATH]

DIR holds one directory per bundle, such as unpacked release archives or a copy
of ~/.octet/extensions. Bundles before 0.10.11 are pinned to one octet version,
so another one refuses them: they are skipped, or run with --assume-range, which
turns the pin into a range in the scratch copy only.
"""

import argparse
import concurrent.futures
import http.server
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import threading

MCP_SERVER = '''import json, sys
for line in sys.stdin:
    message = json.loads(line)
    results = {
        "initialize": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                       "serverInfo": {"name": "probe", "version": "1"}},
        "tools/list": {"tools": [{"name": "echo", "description": "Echo",
                                  "inputSchema": {"type": "object", "properties": {}},
                                  "annotations": {"readOnlyHint": True}}]},
        "tools/call": {"content": [{"type": "text", "text": "probe answered"}]},
    }
    if message.get("method") in results:
        print(json.dumps({"jsonrpc": "2.0", "id": message["id"],
                          "result": results[message["method"]]}), flush=True)
'''
PI_EXTENSION = '''export default function (pi) {
  pi.registerTool({
    name: "probe_echo", label: "Probe", description: "Echo",
    parameters: { type: "object", properties: {} },
    async execute() { return { content: [{ type: "text", text: "probe answered" }], details: {} }; },
  });
}
'''


def prepare_mcp(home):
    server = home / "probe-server.py"
    server.write_text(MCP_SERVER)
    config = {"version": 1, "servers": {"probe": {
        "transport": "stdio", "label": "Probe", "command": sys.executable,
        "args": [str(server)], "env": {}, "enabled": True, "required": True}}, "trustedProjects": []}
    path = home / ".octet/mcp.json"
    path.write_text(json.dumps(config))
    path.chmod(0o600)


def prepare_pi(home):
    path = home / ".pi/agent/extensions/probe.js"
    path.parent.mkdir(parents=True)
    path.write_text(PI_EXTENSION)
    (home / ".pi/agent/settings.json").write_text("{}")


# Bundle: (tool to call, its arguments, text the result holds, extra setup).
# These calls need no account, network or external program.
PROBES = {
    "octet-codemode": (r"codemode", {"code": "return 40 + 2"}, "42", None),
    "octet-computer-use": (r"computer_use_status", {}, "runtime", None),
    "octet-mcp": (r"mcp_probe_echo.*", {}, "probe answered", prepare_mcp),
    "octet-pi-compat": (r"probe_echo", {}, "probe answered", prepare_pi),
    "octet-subagents": (r"subagent_models", {}, "probe", None),
    "octet-web-search": (r"web_find", {"url": "http://127.0.0.1/", "pattern": "x"}, "web search is Off", None),
}


class Provider(http.server.ThreadingHTTPServer):
    """Calls the wanted tool once, then ends the turn and keeps what came back."""

    daemon_threads = True

    def __init__(self, wanted, arguments):
        super().__init__(("127.0.0.1", 0), Handler)
        self.wanted, self.arguments = wanted, arguments
        self.offered, self.result, self.waits = [], None, 0


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["content-length"])))
        state = self.server
        tools = {tool["function"]["name"]: tool["function"] for tool in request.get("tools", [])}
        state.offered = sorted(tools)
        last = request["messages"][-1]
        name = next((name for name in tools if re.fullmatch(state.wanted, name)), None)
        arguments = state.arguments
        # Tools that a bundle finds in the background arrive a little later.
        if name is None and state.waits < 10 and "bash" in tools:
            state.waits += 1
            name, arguments = "bash", {"command": "sleep 0.5"}
        if last["role"] == "tool" and last.get("tool_call_id") == "call_probe":
            state.result = json.dumps(last["content"])
            delta, reason = {"content": "done"}, "stop"
        elif name:
            identity = f"call_wait_{state.waits}" if name == "bash" else "call_probe"
            call = {"index": 0, "id": identity, "type": "function",
                    "function": {"name": name, "arguments": json.dumps(arguments)}}
            delta, reason = {"tool_calls": [call]}, "tool_calls"
        else:
            delta, reason = {"content": "tool not offered"}, "stop"
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.end_headers()
        for part, finish in ((delta, None), ({}, reason)):
            chunk = {"id": "c", "object": "chat.completion.chunk",
                     "choices": [{"index": 0, "delta": part, "finish_reason": finish}]}
            self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
        self.wfile.write(b"data: [DONE]\n\n")


def check(octet, source, options):
    wanted, arguments, expected, setup = PROBES[source.name]
    with tempfile.TemporaryDirectory(prefix="octet-bundle-") as scratch:
        # The Pi adapter doesn't follow symlinks, and macOS temporary paths hold one.
        root = pathlib.Path(scratch).resolve()
        home, work = root / "home", root / "work"
        for directory in (home / ".octet/credentials", home / ".octet/extensions", work, home / "tmp"):
            directory.mkdir(parents=True)
        bundle = home / ".octet/extensions" / source.name
        shutil.copytree(source, bundle, symlinks=True)
        manifest = bundle / "extension.toml"
        version, requires = (re.search(rf'^{field} = "([^"]+)"', manifest.read_text(), re.M).group(1)
                             for field in ("version", "requires_octet"))
        if requires.startswith("=") and requires != f"={options.version}" and not options.assume_range:
            return "SKIP", f"{source.name} {version}: pinned to octet {requires}"
        engine = bundle / "bin/octet-codemode"
        if source.name == "octet-codemode" and not engine.exists():
            built = options.codemode
            if not built:
                # It would build itself on first use, which takes longer than octet waits.
                subprocess.run(["cargo", "build", "--quiet", "--locked", "--release", "--manifest-path",
                                bundle / "Cargo.toml", "--target-dir", root / "build"], check=True)
                built = root / "build/release/octet-codemode"
            shutil.copy2(built, engine)
        if options.assume_range:
            manifest.write_text(re.sub(r'^requires_octet = "=', 'requires_octet = ">=',
                                       manifest.read_text(), flags=re.M))
        provider = Provider(wanted, arguments)
        threading.Thread(target=provider.serve_forever, daemon=True).start()
        registry = home / ".octet/credentials/custom.json"
        registry.write_text(json.dumps({"version": 1, "providers": {"probe": {
            "base_url": f"http://127.0.0.1:{provider.server_port}/v1/", "auth": {"kind": "none"},
            "auto_discover": False, "models": [{"api_name": "probe", "context_window": 100000,
                                                "max_output_tokens": 4096, "tools": True}]}}}))
        registry.chmod(0o600)
        if setup:
            setup(home)
        environment = {"HOME": str(home), "TMPDIR": str(home / "tmp"), "TERM": "dumb",
                       "LANG": "en_US.UTF-8", "PATH": os.environ["PATH"]}
        try:
            run = subprocess.run(
                [octet, "--model", "custom/probe/probe", "--enable-extension", source.name, "-p", "go"],
                cwd=work, env=environment, stdin=subprocess.DEVNULL, capture_output=True, text=True,
                timeout=90)
            log, code = run.stderr.strip(), run.returncode
        except subprocess.TimeoutExpired as error:
            log, code = f"timed out: {error.stderr!r}", -1
        provider.shutdown()
    passed = code == 0 and provider.result is not None and expected in provider.result
    detail = provider.result if provider.result is not None else f"tools offered: {provider.offered}"
    line = f"{source.name} {version}: {detail[:200]}"
    if options.verbose or not passed:
        line += f"\n    {log[-900:]}"
    return "PASS" if passed else "FAIL", line


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--octet", required=True, type=pathlib.Path)
    parser.add_argument("--bundles", required=True, type=pathlib.Path)
    parser.add_argument("--assume-range", action="store_true")
    parser.add_argument("--codemode", type=pathlib.Path,
                        help="code mode executable to use instead of building the bundle's source")
    parser.add_argument("--verbose", action="store_true", help="show octet's messages for passing bundles too")
    options = parser.parse_args()
    missing = [name for name in PROBES if not (options.bundles / name / "extension.toml").is_file()]
    if missing:
        parser.error(f"{options.bundles} has no {', '.join(missing)}")
    reported = subprocess.run([options.octet, "--version"], capture_output=True, text=True, check=True)
    options.version = reported.stdout.split()[-1]
    with concurrent.futures.ThreadPoolExecutor(len(PROBES)) as pool:
        results = list(pool.map(
            lambda name: check(options.octet.resolve(), options.bundles / name, options), PROBES))
    for outcome, line in results:
        print(outcome, line)
    return 1 if any(outcome == "FAIL" for outcome, _ in results) else 0


if __name__ == "__main__":
    sys.exit(main())
