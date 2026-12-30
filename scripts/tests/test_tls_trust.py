"""Every production HTTP client shares octet-ai's TLS trust (crates/octet-ai/src/tls.rs).

A reqwest client built without it trusts only the bundled public roots. That
works on a home network and fails behind TLS inspection or a private CA, so
nothing but this check would notice a new client that forgot it.
"""

import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CLIENT = re.compile(r"\b(?:Client|ClientBuilder)::(?:builder|new|default)\(\)")
TEST_MODULE = re.compile(r"^#\[cfg\(test\)\]\n\s*(?:pub(?:\(crate\))? )?mod \w+ \{", re.MULTILINE)
TEST_FILE = re.compile(r"(?:^|/)tests?(?:/|\.rs$)|_tests?\.rs$")


def production_clients():
    for path in sorted((ROOT / "crates").glob("*/src/**/*.rs")):
        name = path.relative_to(ROOT).as_posix()
        if TEST_FILE.search(name):
            continue
        source = path.read_text(encoding="utf-8")
        inline_tests = TEST_MODULE.search(source)
        lines = source[: inline_tests.start() if inline_tests else None].splitlines()
        for number, line in enumerate(lines, 1):
            if "reqwest" in line and CLIENT.search(line):
                yield f"{name}:{number}", " ".join(lines[number - 1 : number + 1])


class TlsTrustTests(unittest.TestCase):
    def test_every_production_http_client_uses_the_shared_trust(self):
        clients = dict(production_clients())
        self.assertGreater(len(clients), 10, "the scan found no clients; has the layout changed?")
        missing = [where for where, text in clients.items() if "use_preconfigured_tls(" not in text]
        self.assertFalse(missing, f"build these with `tls::client_config()`: {missing}")


if __name__ == "__main__":
    unittest.main()
