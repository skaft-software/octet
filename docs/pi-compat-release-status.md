# Pi extension compatibility: release status and merge notes

## v0.10.5 — qualified on the maintainer’s large installed Pi setup

**Pass.** The maintainer tested [Octet v0.10.5](https://github.com/skaft-software/octet/releases/tag/v0.10.5)
with the large, extension-heavy Pi setup used for release qualification. All
qualifications for that setup passed. This was a real installed setup, not a
load-only or synthetic harness run. See the [maintainer qualification record](https://github.com/skaft-software/octet/issues/671#issuecomment-7022153445).

The next release’s Pi work is to integrate the remaining parity changes and
verify them on the integrated candidate, not to requalify the unchanged
v0.10.5 baseline. This result does not certify other setups or platforms.

## Historical v0.10.0 development evidence

The remainder of this page is a **dated development-evidence record**, not current artifact status.
See the [v0.10.0 release notes](releases/v0.10.0.md) for the community launch,
the [Pi guide](pi-compatibility.md) for setup, and the versioned release page for
actual downloads and qualification. Historical results below retain their scope.

Dated evidence for Pi 1.0.2 compatibility, retained during local octet 0.10.0
release-candidate preparation.
It records observed behaviour; it is not a frozen release or a publication approval. Row-level detail is in the [extension API
ledger](pi-extension-api.md), and the user-facing scope is in
[compatibility](pi-compatibility.md).

## Release checks and follow-up acceptance

The broader installed-setup acceptance target includes enabled package selection,
settings and slash commands, configuration precedence, and extension UI/editor/
footer mutations in Tern. Discovery, registration, a synthetic host, or an old
local receipt does not qualify that target. Original dependency-bearing setup
and combination journeys need exact-source evidence. The exhaustive setup/platform
matrix is follow-up work, not a prerequisite for the experimental community launch.

The historical frozen candidate `9477eebb52d2f0818ce54b3b0b29be581f917122` failed
hosted Linux and macOS tests despite successful quality and archive jobs.
Observed blockers include native input/selection and activity-resize contracts,
Pi session replacement, unstable RPC message timestamps, multiline path-led
prompt classification, and the absence of an actionable Settings mirror flow.
These historical results do not qualify later trees or establish current failures.

Release gates remain exact-head green PR CI, approved merge with valid required
checks, green main CI, signed publication and fresh public-install smoke.
Clean-tree packaging remains mandatory. Historical receipts below never qualify
changed source; broader original-setup replay and visual comparisons remain
separate follow-up evidence.

## Local qualification recorded 2026-10-09

Octet is a **Pi-compatible harness that will evolve**. The integrated launch fixes
have local evidence, but the release and an existing power-user setup remain
**not qualified**. The dated records below are historical, not current failures
or current-package acceptance.

| Check | Observed result | Boundary |
| --- | --- | --- |
| Coding-agent library | 2,724 passed, 0 failed, 3 ignored | Synthetic/native-host tests |
| Agent / AI libraries | 1,116 (2 ignored) / 553 passed, 0 failed | Unit and loopback fixtures |
| Workspace Clippy | All targets pass with `-D warnings` | Local macOS build |
| Adapter plus native editor/phase-2 suites | 926 tests: 905 passed, 0 failed, 21 optional skips | Built Rust editor host and hash-verified offline Pi source references |
| Native-peer / busy-slash / startup-mouse PTY | 32 / 11 / 23 passed | Real CLI with synthetic peers/providers; startup cases run in bounded groups |
| Real headless Tern UX | 15 checks passed | Pending-startup draft/mention recovery, caret/history, rapid thinking, busy menus, exactly two admitted mock requests |

The earlier `trace.jsonl` acceptance and compaction completion race are green in
the current library run. The native-backed editor and its ownership suite are
also green; this does not qualify every original custom editor or footer.

Package selection now covers local-file singletons as well as directory/npm/git
packages, including empty filters, exclusions, unsupported selectors and ordered
`autoload:false` project deltas. Reviewed static-source/registration hashes,
workspace trust and session-only model/thinking defaults are checked before
activation. Synthetic coverage does not establish existing-setup task acceptance.

Remaining gates: actual dependency-bearing Pi setup tasks, attended macOS/Tern
and real-provider journeys, native Linux/Windows, exact packaged candidate and
public-install qualification. No live share upload, installation or release was
performed. The original user metadata warning remains undiagnosed; checked macOS
`/tmp` alias and synthetic inventory persistence tests are bounded evidence.

## Routes

Octet runs Pi extensions in a Node subprocess through `octet-pi-compat`:

- **Path A (default).** Octet's own adapter: the `pi` API object and Pi package
  imports are Octet-written and forward to the Rust host over JSON-RPC. Tool
  authorization, sessions, persistence and the terminal stay Octet's. Anything
  unsupported is refused loudly.
- **Installed-Pi fallback (opt-in, experimental).** Same adapter and host
  boundary, but imports the shims lack or refuse resolve to the user's managed
  Pi install (1.0.2 through 1.x). Selected with `--pi-runtime installed` or
  `"pi_runtime": "installed"` in `bridge.json`. See
  [pi-compatibility.md](pi-compatibility.md#installed-pi-fallback-experimental-opt-in)
  for what it gives up. Path A failures it can fix report
  `pi_compat_fallback_eligible` with the names involved.

## Historical verification (2026-10-06)

- Adapter suite: `npm test` in `extensions/octet-pi-compat` -> **839 tests, 812
  passed, 0 failed, 27 skipped**, exit 0 (2026-10-06, Node 25.9.0). The skips are
  the original-factory probes that require explicitly supplied reviewed
  entrypoints.
- Native module evidence (real Rust host, scripted provider): the table below
  inventories test functions in the current local 0.10.0 candidate source, not a
  rerun of the historical suite. Historical aggregate results stay unchanged.
  Run one with
  `cargo test -p octet-coding-agent --lib --locked <module>`; the scripted local
  provider replaces inference only. The filtered run behind this table reported
  `155 passed; 1 failed; 1 ignored`, and the single failure is the interactive
  acceptance recorded at the end of this section.

| Module | Tests | Covers |
| --- | --- | --- |
| `pi_baseline_contract_tests` | 8 | baseline registration and lifecycle, shortcuts, the event bus, session entries, committed session-name receipts and compaction/tree hooks |
| `pi_context_contract_tests` | 5 | context/prompt projections and live-command system-prompt reads/refusals |
| `pi_exec_contract_tests` | 3 | exact argv, controlled-policy approval/refusal, timeout and cancellation |
| `pi_helper_import_tests` | 3 | public helper imports, matrix key/package helpers, absent optional properties |
| `pi_messages_tests` | 11 | text/images, public message events, persistence/resume, delivery, tool pairing, repeated compaction/restart and hook-fault/wire qualification |
| `pi_model_provider_tests` | 9 | model facts, scoped views, cold interactive startup/reload facts, model/thinking selection, custom and inherited providers, request hooks and custom HTTP delegation |
| `pi_session_replacement_tests` | 14 | replacement, busy-turn deferral, setup/parentSession, withSession, delegation-enabled new/switch, before-hook cancellation and failure, setup-time resource refresh and reload/resource rebuild after a pending request |
| `pi_tool_hooks_tests` | 15 | tool call/result hooks, ordering, cancellation and images |
| `pi_tools_surface_tests` | 7 | authoritative tool catalogs/selection and native-admitted command/prompt/available-skill catalogs with provenance, reload, withdrawal and retained callbacks; late registration with startup/resource-hook ACKs, startup ordering, headless exactly-once startup and failed-worker admission refusal |
| `pi_ui_contract_tests` | 15 | dialogs, the tool-guard confirmation dialog, overlays, editor identity, notification admission, the pre-native input lane (including a slow listener) and editor calls during prompt hooks |
| `pi_completion_tests` | 6 | composer completions through the real App, adapter and input loops |
| `pi_renderers_tests` | 4 | real App/adapter transcript renderers, persistence, invalidation, resize, Tern and Kitty images under idle/streaming wheel scroll, short-terminal custom editor caret |
| `resource_paths::pi_app_tests` | 8 | startup/reload, callback errors, failed mutation, imported default theme and deferred headless model facts |
| `mcp_native_tests` | 3 | registration/replacement, execution, removal/cleanup, headless startup and missing-resident refusal |
| `pi_original_clm_tests` | 1 (ignored) | original `pi-clm`, source unavailable here |

These qualify the tested cases, not every member of a ledger row and not the
whole original extension corpus. Library-wide pass counts are not restated here:
run the suites above plus `cargo test -p octet-coding-agent` to reproduce them on
your tree.

One interactive acceptance outside these modules is red on this machine at this
tip: `typed_pi_command_is_published_and_executes_without_extension_menu` reads a
missing `trace.jsonl` (`active_run_commands_and_steering_tests.rs:876`), both in
a filtered run and in isolation. It is not module evidence for the rows above and
is not repaired by this documentation work.

## Real-package matrix (recorded 2026-10-06)

34 published Pi packages were loaded against a merged candidate build with
isolated CLI configuration and a scratch workspace (`~/.octet` untouched):
**7 pass, 12 blocked by Octet defects, 11 blocked by prerequisites the test
machine did not have, and 4 that are not extension factories.** The recorded
failures include a refused completion registration, an `extension stdout closed`
adapter exit, a PTY footer timeout in `pi-powerline-footer`, and
`session_append_process_retired` during provider-context preparation in
`pi-web-access`. Later shim and crash repairs have not been re-measured against
the matrix. See [compatibility](pi-compatibility.md#real-package-matrix-recorded-2026-10-06).

## Example extensions (recorded load and registration sample)

Pi 1.0.2 ships 79 example extensions in
`packages/coding-agent/examples/extensions`. Each was loaded with
`runner.mjs --inspect` (no host attached), first on path A, then on the
fallback if path A failed:

| Route | Count | Extensions |
|---|---|---|
| Path A | 67 | all others |
| Fallback only | 4 | `bash-spawn-hook`, `ssh`, `minimal-mode`, `built-in-tool-renderer` (Pi built-in tool factories) |
| Needs its own `npm install` (as in Pi) | 4 | `custom-provider-anthropic`, `gondolin`, `sandbox`, `with-deps`; not verified here, no installs were run |
| Deferred host feature | 4 | `custom-provider-gitlab-duo` (`registerProvider` `oauth`), `debug-provider` (`provider_stream_event`), `jev-router` (`registerVirtualModel`), `project-trust` (`project_trust`) |

Pi 1.4.0's 79 examples, run the same way on 2026-10-28 against real managed
Pi 1.0.2 and 1.4.0 installs, give the same routes as the 1.0.2 table above:
69 load directly (including `debug-provider` and `project-trust`, whose deferred
host features only fail once used), the same 4 need the fallback, the same 4
need their own `npm install`, and `custom-provider-gitlab-duo` and `jev-router`
are refused at load. `configure.mjs --reviewed --from-pi --mirror` imports a Pi
1.4.0 setup with `custom-footer`, `rainbow-editor` and `with-deps`.

Loading and registering is not behavioral qualification. The native suites above
are the behavioral evidence.

## Fixed in this work

- Non-resource factory startup: the resource phase previously returned before
  joining deferred `session_start` hooks when no resource contributor existed.
  Both frontend pumps now settle pending starts first, without loading
  resources or changing the theme. Worker/deadline/owner failures propagate;
  ordinary callback diagnostics retain their existing handling.
- Pi `onTerminalInput`: the adapter previously refused it and the host had only an
  observer-only notification. Unix input is now decoded by octet itself so every
  non-protocol event keeps the exact bytes the terminal produced, and the
  frontend hands that spelling to the negotiated `terminal_input_intercept_v1`
  lane after native reserved actions, the open slash popup and native
  search-query ownership, but before the composer slot editor. The
  adapter keeps Pi's live `Set` ordering (consume, replace, deduplicate identity,
  drop removed listeners, ignore promises) with a slow listener waited for in order and a 1 s
  hang limit for the whole chain behind a latched-off circuit breaker and one bounded diagnostic per owner.
- `artifact/publish` acknowledgement: the host returns `{artifact_id}` (protocol
  reference), the adapter read `id`. Every Pi image failed on the real host while
  synthetic-host tests passed because they replied `{id}`. Fixed both.
- Nested `ctx.executeTool` images: native `ImageSource::Inline` is base64; the
  adapter expected a byte array.
- `agent_settled` dispatched after `agent_end` on `turn/settled`.
- `configure.mjs` reserved every mapped hook (`d7be74f4`), including the
  provider wire hooks; while those are subscribed the host refuses every
  extension-registered provider. They are now reserved only when a factory
  registered them. Resource discovery is likewise reserved only when captured:
  ordinary factories no longer require `resource_paths_v1`, captured resource
  factories still refuse a missing consumer, and uncaptured late subscriptions
  require reconfiguration. No native host feature gate was relaxed.
- Installed-Pi fallback: Pi's built-in tool factories come from installed Pi
  and win over the path A refusal shims; `pi-ai/compat` resolves to installed
  Pi; path A reports refused built-in factories and that subpath as
  fallback-eligible.
- Stale native tests: the MCP fixture indexed a missing manifest key; the
  `pi_app` hook expectation predated subscribing every mapped hook (`d7be74f4`);
  the hook image test asserted durable media references the session format does
  not have (`ImageSource` is `Url | Inline | ProviderRef`) and now asserts the
  replacement image is persisted exactly once.
- Adapter process crashes found by the matrix: `extension stdout closed` in
  `pi-mcp-adapter`, `pi-lsp-extension` and permission-system startup refusals,
  and the completion-chain ordering race where a query that arrived immediately
  after the initialize reply was refused.
- The completed set of inherited native operation/composition failures (host
  tools reserved before catalog publication, resource hooks captured only when
  registered, the actual selected model supplied to the unchanged D11 factory)
  and the ordered-hook cancellation accounting, plus the `pi_session_replacement`
  parent-linkage and writable-setup cases.

## Unresolved compatibility work and decisions

- **Broader original-editor qualification remains open.** The current adapter
  exports a native-backed Editor facade with synchronous Rust-host editing, and
  the pinned editor corpus plus phase-2 ownership acceptance are green locally.
  Existing custom-editor/footer setups still require task-level qualification;
  neither the pinned corpus nor synthetic ownership cases establish that gate.
- Native-backed Pi built-in tool factories on path A: `createBashTool` and
  friends returning Pi-shaped tools that call Octet's native tools through
  `ctx.executeTool`, so they need no fallback. Pi's `read`/`edit`/`write` match
  native arguments; `bash` maps `timeout` seconds to `timeout_ms`;
  `grep`/`find`/`ls` have no native equivalent. Custom `operations` (as in
  `ssh`) still need the fallback.
- Host permission prompt that offers the fallback. A proposal (uncompiled) is
  summarized below; `configure.mjs` must also learn to capture with installed Pi.
- Offering native `agent_sessions` to `octet-pi-compat`
  (`crates/octet-coding-agent/src/extensions/lifecycle.rs`, currently only
  `octet-subagents`), so Pi `createAgentSession` spawns native Octet agents.
- Host features above: provider OAuth for extension providers,
  `provider_stream_event`, `project_trust`, virtual models.
- Provider inheritance and the original Anthropic-attribution callback's OAuth
  request signing; never substitute an invented credential. Reviewed
  `modelRegistry.getApiKeyAndHeaders` disclosure is the only key/header
  credential path, and it resolves one named provider/model (see the adapter
  README).
- Remaining UI/editor setters and original-extension combination qualification,
  Windows `pi.exec`, MCP HTTP/credentials. Native transcript consumers and
  native-to-Pi active-theme synchronization are implemented; their existence is
  not full original-extension qualification.

### Fallback prompt proposal

Map the adapter's `-32030` initialize error to a data-free
`ExtensionRuntimeFailure::PiCompatFallbackEligible`; build the offer from
host-read `bridge.json` with recomputed entrypoint hashes; add an
`/extensions` menu item using `extension_confirmation_picker` with
`destructive: true`, default no; persist approval in user config only, keyed to
the manifest and entrypoint digests; on reload append `--pi-runtime installed`
while the approval matches.

## Using this record

This page is a dated record of the candidate's Pi compatibility work. It is not
authority to commit, rebase or overwrite another writer, and it does not
substitute for re-running the native and adapter suites after a source change.
The original rainbow and Doom/footer PTY passes qualify the observed binary, not
a frozen candidate. The earlier original `/draw` acceptance remains historical;
the currently installed `termdraw` factory is a different command, not that
fixture.
