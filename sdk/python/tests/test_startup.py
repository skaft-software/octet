"""What an extension pays at start: loaded modules and the start-up trace."""

import json
import os
from pathlib import Path
import subprocess
import sys
import time
import unittest

SDK = Path(__file__).resolve().parents[1]

MINIMAL = '''
from octet_extension import Extension

extension = Extension()


@extension.tool(name="hello", description="Say hello")
def hello(arguments):
    return "hello"
'''

# The modules a tool-only extension needs. Adding one here makes every Python
# extension start slower, so the optional parts load on first use instead.
MINIMAL_MODULES = [
    "octet_extension",
    "octet_extension.cache_warming",
    "octet_extension.extension",
    "octet_extension.protocol",
]


def python(source, *, trace=None, stdin=""):
    environment = {
        name: value for name, value in os.environ.items()
        if not name.startswith("OCTET_")
    }
    environment.update({
        "PYTHONPATH": str(SDK),
        "PYTHONDONTWRITEBYTECODE": "1",
        "OCTET_EXTENSION_API_VERSION": "0.4",
        "OCTET_EXTENSION_NAME": "minimal",
    })
    if trace is not None:
        environment["OCTET_STARTUP_TRACE"] = trace
    return subprocess.run(
        [sys.executable, "-c", source], input=stdin, capture_output=True,
        text=True, env=environment, timeout=30, check=False,
    )


def loaded_modules(source, packages=("octet_extension",)):
    report = (
        "\nimport json, sys\n"
        "print(json.dumps(sorted(name for name in sys.modules"
        " if name.split('.')[0] in %r)))\n" % (packages,)
    )
    result = python(source + report)
    if result.returncode:
        raise AssertionError(result.stderr)
    return json.loads(result.stdout)


class LazyImportTests(unittest.TestCase):
    def test_a_minimal_extension_loads_only_what_it_uses(self):
        self.assertEqual(loaded_modules(MINIMAL), MINIMAL_MODULES)

    def test_artifact_encoding_waits_for_the_first_artifact(self):
        self.assertEqual(loaded_modules(MINIMAL, ("hashlib", "base64")), [])

    def test_using_an_optional_part_loads_that_part(self):
        self.assertIn(
            "octet_extension.diagnostics",
            loaded_modules("from octet_extension import Diagnostic\n"),
        )
        self.assertNotIn(
            "octet_extension.event_bus",
            loaded_modules("from octet_extension import Diagnostic\n"),
        )

    def test_every_public_name_still_works(self):
        result = python('''
import importlib
import octet_extension

listed = dir(octet_extension)
for name in octet_extension.__all__:
    value = getattr(octet_extension, name)
    assert name in listed, name
    assert getattr(octet_extension, name) is value, name
    home = getattr(value, "__module__", None)
    if isinstance(home, str) and home.startswith("octet_extension."):
        assert getattr(importlib.import_module(home), name) is value, name

scope = {}
exec("from octet_extension import *", scope)
missing = [name for name in octet_extension.__all__ if name not in scope]
assert not missing, missing

# Submodules stay reachable as attributes, as they were when loaded eagerly.
for module in ("bulk", "diagnostics", "event_bus", "resources", "typed"):
    assert getattr(octet_extension, module).__name__ == "octet_extension." + module

try:
    octet_extension.not_a_name
except AttributeError as error:
    assert "not_a_name" in str(error), error
else:
    raise SystemExit("an unknown name must raise AttributeError")
''')
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_submodules_are_reachable_before_any_name_from_them(self):
        result = python(
            "import octet_extension\n"
            "assert octet_extension.event_bus.EventBusKernel\n"
        )
        self.assertEqual(result.returncode, 0, result.stderr)


class StartupTraceTests(unittest.TestCase):
    PHASES = [
        "sdk.python.import.begin:minimal",
        "sdk.python.import.ready:minimal",
        "sdk.python.run.begin:minimal",
        "sdk.python.initialize.ready:minimal",
    ]
    INITIALIZE = json.dumps({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "api_version": "0.4",
            "protocol": {
                "version": "0.4",
                "limits": {"max_concurrent_requests": 4},
            },
        },
    }) + "\n"

    def run_extension(self, trace):
        return python(MINIMAL + "\nextension.run()\n", trace=trace, stdin=self.INITIALIZE)

    def lines(self, result):
        return [line for line in result.stderr.splitlines() if line.startswith("octet-startup: ")]

    def test_tracing_is_silent_unless_it_is_on(self):
        for value in (None, "", "0"):
            with self.subTest(value=value):
                result = self.run_extension(value)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.lines(result), [])

    def test_phases_are_measured_from_the_time_octet_started_the_process(self):
        started = time.time_ns() // 1000
        result = self.run_extension(str(started))
        total = time.time_ns() // 1000 - started
        self.assertEqual(result.returncode, 0, result.stderr)
        elapsed = []
        for line, phase in zip(self.lines(result), self.PHASES):
            prefix = "octet-startup: %s elapsed=" % phase
            self.assertTrue(line.startswith(prefix) and line.endswith("us"), line)
            elapsed.append(int(line[len(prefix):-2]))
        self.assertEqual(len(elapsed), len(self.PHASES), result.stderr)
        self.assertEqual(elapsed, sorted(elapsed))
        self.assertGreater(elapsed[0], 0, "starting Python takes time")
        self.assertLessEqual(elapsed[-1], total)
        # The protocol stream carries only the reply.
        self.assertEqual(json.loads(result.stdout.splitlines()[0])["id"], 1)

    def test_a_plain_switch_measures_from_the_sdk_import(self):
        # `OCTET_STARTUP_TRACE=1` set by hand has no start time to measure from.
        lines = self.lines(self.run_extension("1"))
        self.assertEqual(len(lines), len(self.PHASES), lines)
        self.assertEqual(lines[0], "octet-startup: sdk.python.import.begin:minimal elapsed=0us")


if __name__ == "__main__":
    unittest.main()
