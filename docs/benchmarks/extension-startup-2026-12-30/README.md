# Starting a Python extension, 2026-12-30

How long octet takes to start one minimal Python extension that registers a single
tool, before and after three changes for [#665](https://github.com/skaft-software/octet/issues/665).

Median (fastest to slowest) of 40 launches each, in milliseconds:

| Step | 3.14 before | 3.14 after | 3.12 before | 3.12 after |
| --- | --- | --- | --- | --- |
| Check Python and launch | 41.4 (40.3–43.8) | 14.3 (13.7–15.6) | 31.2 (30.1–32.6) | 12.9 (12.1–13.6) |
| Interpreter start and handshake | 10.6 (10.2–11.2) | 10.2 (9.8–10.8) | 9.8 (9.3–10.5) | 9.5 (9.1–10.1) |
| SDK import | 56.0 (55.5–57.2) | 35.1 (34.6–35.6) | 40.8 (40.4–41.9) | 26.1 (25.7–26.7) |
| The extension's own registrations | under 0.1 | under 0.1 | under 0.1 | under 0.1 |
| octet's work around it | 8.9 (6.8–10.0) | 2.4 (2.3–2.5) | 8.9 (6.6–9.9) | 2.4 (2.3–2.6) |
| **Extension ready** | **116.8 (114.2–121.2)** | **62.1 (61.1–63.9)** | **90.6 (87.4–93.4)** | **51.0 (49.8–52.4)** |
| Whole `octet --print` run | 209.8 (202.0–216.2) | 156.4 (144.7–166.1) | 183.4 (172.2–187.9) | 143.4 (132.8–150.4) |

Each row is its own median, so the steps do not add up exactly.

## What changed

- **Check Python and launch:** octet starts Python once to check its version and that
  `venv` and `ensurepip` are installed. It now looks for those two modules without
  importing them.
- **SDK import:** the SDK loads typed tools, bulk data, resources, diagnostics, the
  event bus and artifact encoding on first use.
- **octet's work around it:** octet no longer forces the temporary copy of the entry
  file to disk. The copy is only read by the process started right after it.

On Python 3.14 the minimal extension loads 65 modules instead of 86. It no longer
imports `octet_extension.bulk`, `.diagnostics`, `.event_bus`, `.resources` and `.typed`,
nor `base64`, `binascii`, `fcntl`, `fnmatch`, `glob`, `grp`, `hashlib`, `ntpath`, `pathlib`, `pwd`,
`struct` and `unicodedata`; the rest are parts of those packages.
`sdk/python/tests/test_startup.py` fails if the optional parts load at start again.

## How it was measured

- MacBook with Apple M3 and 16 GB of memory, macOS 27.0, on mains power, load average 1.7.
- Release builds with Rust 1.89.0: before is `27b900272`, after is `6b57b284b`. Each
  extension used the SDK from the same commit. The JSON files hold both SHA-256 sums.
- CPython 3.14.0 and 3.12.13. The builds took turns, after one launch each that is not counted.
- The provider is a local stand-in that answers `ok`. The home directory is new and
  nothing leaves the machine.

```sh
python3 docs/benchmarks/extension-startup-2026-12-30/measure.py \
  --before /path/to/old/octet /path/to/old/source \
  --after /path/to/new/octet /path/to/new/source \
  --python /folder/with/python3 --runs 40 --json result.json
```

Every launch: [Python 3.14](python-3.14.json), [Python 3.12](python-3.12.json).

## Limits

- One machine, with files already in the system's cache. A first start after a reboot
  is slower.
- One extension with no imports of its own. The time an extension spends on its own
  imports comes on top; the [SDK guide](../../../sdk/python/README.md#keep-start-up-short)
  shows how to see it.
- Pi extensions run on Node and are not measured here.
