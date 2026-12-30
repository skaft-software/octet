# Representative Pi evidence — 2026-12-30

[Machine-readable run](representative.json): **17 passed, 0 failed, 0 skipped**;
124 paired comparisons and 17 migration-safety checks pass. There are no extra
octet writes to the isolated Pi agent directories. Nine unchanged Pi examples and
eight synthetic fixtures execute against the real CLIs and a loopback
provider. The octet binary, Pi build, harness, lockfile and factory digests are
recorded.

Reference: published Pi **1.12.0**; reviewed source snapshot
`145f6b3a1f9239e82e587ad60a17290227ae1b55`. Citations in each journey resolve under
that snapshot's root. Platform: macOS arm64, Node 22.20.0. This is a debug build of
a clean checkout at `9623a2b7b`, not a release build. Paths in this snapshot use
`<repo>` / `<pi>` / `<target>`; normal run outputs retain exact paths.

| Surface | Result | Exercised behavior |
|---|---|---|
| Commands | pass | unchanged command catalog, selector, confirmation and source notification |
| Tools / dependencies | pass | unchanged hello and with-deps execution, schemas and tool-result wire content; a slash command from a package folder with a pinned npm dependency, whose files stay unchanged |
| Input / context hooks | pass | ordered input transforms, handled suppression, later input and context edits |
| Provider hooks | pass | chained actual payload/header edits and two real HTTP response observations |
| UI components / panels | pass | unchanged footer toggle, its totals after an answer, one row at 44 columns, `/reload`, status lifecycle, above/below widgets and overlay input/dismissal |
| Editors / dialogs | pass | unchanged animated editor, erase/submit, input dialog and native prefill |
| Session operations | pass | private append/name/leaf, cancellation, writable setup, new and return to original session, later request |
| Branch summaries | pass | selecting an earlier message, summarizing the branch that is left, and the next request |
| Compaction | pass | before/after hooks, actual summary calls, durable entry, void return, completion and later request |
| Model switching | pass | applied selection, previous/current model event and next request using new model |
| Members added in Pi 1.10–1.12 | pass | pending tool namespaces, the dialog's blocked kind and `systemPromptOptions.model` |
| Terminal input hang | **deviation asserted** | native test retains typing and reports one disabled listener after the documented 1 s limit |

The previous published run had 16 journeys. This one adds `duration-command` and
four checks to `custom-footer`.

The terminal-input deviation is registered in
[`docs/pi-compat-deviations.md`](../../../docs/pi-compat-deviations.md#security-invariants-not-compatibility-refusals).
Pi `packages/tui/src/tui.ts:1503-1518` runs its listener chain synchronously without
a hang limit; `native_pi_terminal_input_hung_handler_fails_open_once_without_freezing_typing`
explicitly asserts octet's bound and single diagnostic. This is not counted among
the 17 paired passes.

## Supplemental regression rows

These existing suites were executed at the same commit, not reimplemented or
counted as PTY journeys:

| Report | Coverage / evidence |
|---|---|
| #577 transcript-flood error | `issues.test.mjs` asserts once-per-extension/stage diagnostics across repeated callback faults, with later handlers still running; `issue-dispatchers.test.mjs` covers input/context-adjacent/provider dispatch faults. |
| #578 rendering/thinking | `native_pi_chrome_controls_existing_loader_title_and_tool_disclosure` covers working/hidden-thinking setters, one rendered loader, disclosure and reset; unchanged rainbow editor exercises styled rendering. Full original thinking-rendering setup is **NOT RUN**. |
| #587 slow/failed load | `handler-budget.test.mjs` covers stalled imports/factories and healthy siblings; `pi-mirror-cold-start.test.mjs` covers failed capture and dependency recovery; native startup tests cover failed-worker admission. |

- Adapter: **1714 passed, 34 optional skips, 0 failed**
- `native_pi_`: **80 passed, 0 failed**
- Coding-agent library: **3631 passed, 4 ignored, 0 failed**
- Harness selftests: **10 passed, 0 failed**

OAuth/live providers, `provider_stream_event`, the full original rendering setup,
arbitrary package combinations and independent human reproduction remain **NOT RUN**.
The [existing deviation register](../../../docs/pi-compat-deviations.md) remains
authoritative for unexercised API gaps; these results do not certify an extension
or close every acceptance criterion of #663.
