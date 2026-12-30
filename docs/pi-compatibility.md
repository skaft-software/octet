# Pi compatibility

**v0.10.0 was octet's first Pi-compatible release.** Use your existing Pi
extensions, skills, prompt templates, themes and custom UI with a native Rust
agent. Enable the optional `octet-pi-compat` adapter to bring your Pi setup.

We're working toward full compatibility with existing Pi setups. The adapter
follows **Pi 1.12's public extension API**, works with managed Pi installs from
1.0.2 through 1.x (`PI_SUPPORTED_RANGE` is `>=1.0.2 <2.0.0`), and needs Node
22.19+. Rust still owns the agent loop, sessions, permissions and terminal; the
adapter loads extension code, not a second Pi agent. Ordinary octet use does not
need Node.

**Pi 1.12.0 is supported**, and so is every release from 1.6.0 up to it. The
adapter resolves version-specific Pi helpers from the installed Pi for the
version it detects (1.0.2, 1.5.0, 1.5.2, 1.6.0 and 1.12.0 are inventoried, the
releases from 1.6.1 to 1.11.0 share 1.6.0's inventory, and 1.12.0 is the module
surface that answers when no installed Pi does), and a symbol
missing from the active inventory fails loudly naming the symbol and the version
rather than becoming `undefined`. A release newer than the newest inventory is
diagnosed and reuses the nearest older one; a release below 1.0.2, a pre-release,
or another major series is refused. Nothing silently downgrades Pi.

See the [v0.10.10 release page](https://github.com/skaft-software/octet/releases/tag/v0.10.10)
for downloads and the [release notes](releases/v0.10.10.md) for changes.
This checkout describes the v0.10.11 source candidate.
Pi support requires octet 0.10.3 or later; v0.9.6 does not ship the adapter.

For API coverage and known gaps, see the [API ledger](pi-extension-api.md).
For implementation details, see the [adapter README](../extensions/octet-pi-compat/README.md).
The adapter uses the jiti 2.7.0 and TypeBox 1.3.27 that Pi 1.0.2 through 1.12
ship, and pi-tui 1.0.2's components.
Compatibility concerns public extensions, not Pi's private internals or complete CLI.

<a id="use-your-pi-setup"></a>

## Use your Pi setup

With Node **22.19+** and your existing Pi setup, the easiest way is:

```bash
octet migrate pi
```

It shows what it found and asks once before installing and turning on the
adapter (see [Migrating from Pi](pi-migration.md)). The manual equivalent is:

```bash
octet extension install octet-pi-compat
# Installation is inert. Enable only after reviewing your Pi factories:
octet --enable-extension octet-pi-compat
```

For source development, install locked adapter dependencies as described below,
then run `./target/release/octet --extension-dir ./extensions --enable-extension octet-pi-compat`.
To install a downloaded bundle explicitly, use
`octet extension install --path /absolute/path/octet-pi-compat-0.10.10.tar.gz`.

Each time octet starts with the adapter on, it reads this machine's Pi setup
(`~/.pi/agent`, or the directory in `PI_CODING_AGENT_DIR`) and mirrors it for
that session: your enabled Pi extensions, skills, prompt templates, themes,
`keybindings.json` and the global context file. The model and thinking level come
from octet's own config; when Pi's default model differs, octet says so in one
line at startup (switch with `/model`). A Pi footer
extension such as `powerline-footer` draws the footer, so it matches the one in
Pi. Nothing is written to your Pi directory or to octet's saved settings, and
turning the adapter off returns octet to its own setup. Enabling is the review:
it lets the adapter run your enabled Pi extensions with your OS permissions, as
Pi does. Native provider-credential disclosure remains a separate reviewed
opt-in; enabling the stock bundle does not grant it. Native TOML appearance
remains independent. Project `.pi` resources load only in a trusted workspace. It needs
Node 22.19+ on `PATH`.

Because the setup is read at every start, a change you make in Pi shows up the
next time octet starts, with no step in between. An extension that cannot run
under octet is left out and named in `[Extension issues]` at start; the rest of
your setup still loads. octet tries it again at every start, so it loads once
whatever it was missing is there. If that is an npm package, the message names
it. One that is slow is cut off after a few seconds
and named too (see [Slow or stalled extensions](#slow-or-stalled-extensions)). If
the setup itself can't be read, octet starts without it and says why. The
sections below are for a frozen, reviewed snapshot instead of the live mirror.

### Claude Code provider package

The `pi-claude-code` package can register its bundled models and stream through
the installed CLI. Keep the package enabled in Pi and enable the Octet adapter;
no Octet login or credential import is needed. Run `/claude-code-status` to
check whether the CLI is available and signed in. The adapter can pass
`PI_CLAUDE_CODE_COMMAND` and the package's local config-directory/PowerShell
selectors to the reviewed worker. The CLI still owns authentication.

The picker lists the models Pi last discovered for your account (read from
`models-store.json` in your Pi directory, without writing to it or contacting
the network) and falls back to the package's bundled models when Pi has not
discovered any. Run Pi once to refresh the list. Either list does not prove the
CLI is signed in or a particular model is available. Tool schemas with
fractional limits, such as `"minimum": 0.1`, reach the package without those
limits; octet still checks every tool call against the full schema. Visible
thinking and tool results can stream, but opaque thinking signatures are not
stored or replayed by Octet. Redacted thinking is shown as a placeholder.

<a id="explicit-local-setup"></a>

## Bring your Pi extensions

Requires Node **22.19.0 or newer** and an existing managed Pi installation,
**1.0.2 through 1.x**. The entrypoints reject older Node versions before loading adapter
dependencies or factories. Bun's existing execution path remains available but
is separately unqualified. From a source checkout, install dependencies once:

```bash
cd /absolute/path/to/octet/extensions/octet-pi-compat
npm ci --ignore-scripts --no-audit --no-fund
```

Then import your enabled Pi extensions with one setup command:

```bash
node configure.mjs --reviewed --from-pi \
  --output "$HOME/.octet/pi-import/octet-pi-compat"
octet --extension-dir "$HOME/.octet/pi-import" --enable-extension octet-pi-compat
```

Setup uses Pi's resolver, tries each factory on octet's emulated path, then tries
the installed-Pi fallback if loading fails. It prints the chosen route or a skip
reason for every entry. Broken factories are reported. Registration collisions
require an explicit owner choice and fresh review; setup refuses a partial import
rather than silently discarding a factory's other commands. Installed native
manifests alone do not establish active ownership. Reviewed builtin overrides
receive exact manifest grants and require native `builtin_tool_overrides_v1`
admission. Unsupported tool-schema constraints cause an explicit skip, not
constraint removal. Supported patterns are enforced. Loading is not proof that an extension's commands, hooks or UI work.
Failing callbacks are reported and isolated; explicit vetoes and failed host
mutations remain authoritative. Generated configuration records
the executable; using Bun does not establish Node or Bun compatibility qualification.

`--reviewed` accepts executing the enabled factories and their imports, including
installed Pi code on the fallback route, with your OS permissions. Setup does not
import credentials, change Pi settings, or enable the bridge. It snapshots enabled
Pi palettes as native `pi-*` themes and makes the selected palette this session's
startup preference; explicit `--theme`/`OCTET_THEME` wins. Saved settings are not
rewritten. Pi helpers and remote components receive the imported palette, and
native theme selection supplies updated palette snapshots and invalidates their
render caches. This implemented synchronization is not qualification of composed
editor/footer lifetimes across theme changes. Native TOML appearance and extension
surface ownership remain separate; enabling extensions does not disable native
customization. While enabled, the bridge also exposes current enabled Pi themes in `/theme` at startup and
`/reload`, even without mirror mode. This read-only palette discovery does not
expand executable grants or change Pi/Octet settings. Invalid or over-budget
palettes are diagnosed; disabling the extension withdraws them. The built-in
`pi` theme is Pi 1.0's default system palette and works without the bridge.
Missing packages are not installed. The Pi install location is recorded, so a different
HOME at runtime does not hide it. A Pi upgrade requires reconfiguration.

### Pi packages octet replaces

For now, a few Pi packages overlap a first-party octet feature. octet uses its
own version and does not load the Pi package, printing one line at startup:

| Pi package | octet uses instead | Startup line |
|---|---|---|
| `@narumitw/pi-goal` | built-in `/goal` | `pi-goal: octet uses its built-in /goal` |
| Pi codemode (`"defaultTools": ["+codemode"]`) | the `octet-codemode` bundle, when installed and admitted | — |

Matching is by exact npm package name. Behavior follows octet's feature, not
the Pi package: for example, codemode's `tools.bash` resolves to octet's
`stdout`/`stderr`/`exit_code` result, and `/goal` text is handled by octet's
command. See the [codemode README](../extensions/octet-codemode/README.md).

### Command names and native access

Pi commands retain names such as `/mcp:start`. Commands registered during
`session_start` become discoverable and callable after the host acknowledges
the registration. Pi extensions may use octet-only built-in names such as `/goal`;
`/octet:goal` still invokes octet's native command. Pi 1.0.2 built-in command
names retain native precedence; conflicting
extension commands are available as `/<extension-owner>:<command>`.

Extension slash commands submitted in the composer execute immediately while a
response is running, as in Pi. The response keeps running if a handler fails or
times out; a warning names the extension and command. `pi.appendEntry()` commits
through the running response's original session writer before returning, including
while parallel tools, background settlement, video preparation, retries or response
hooks await. Durable receipts make the appended entries available
to the command's immediate session getters. Busy commands start with current
same-owner history and retain append access after the response settles. Intervening gaps
that exceed the inline receipt count or byte limit resynchronize through
bounded snapshots without replaying writes.
Concurrent commands keep independent receipt cursors; a malformed receipt warns
and fails only its invocation. Adapter retirement skips pending
response observations with a warning; committed entries and handlers are not
replayed. A handler requesting a session replacement still waits for the current
response to settle before the native host lends it the session writer.
Built-in native commands and prompt templates retain their existing scheduling.

`pi-subagents` loads through the adapter like any other Pi package; it is not
excluded as a replacement package. When `octet-subagents` is enabled and admitted,
its tool names remain authoritative: conflicting Pi tools are withheld from the
model at startup and during late registration. One warning names the Pi package
and conflicting tools; repeated registrations do not repeat the warning in that
adapter process. Unrelated package tools and commands remain available. Disabling
`octet-subagents` restores the Pi tools under their original names on reload.
See [Subagents](subagents.md) for the native fleet and wait contract.

Other Pi tools take precedence over optional first-party octet extension tools
with the same names, without disabling either process or unrelated tools.
Overrides of native tools such as `read` and `bash` still require their explicit
reviewed builtin-override grants.

<a id="mirror-your-pi-setup"></a>

### Mirror your Pi setup

The stock bundle already uses automatic mirroring on explicit
enablement. The following generated bridge is a distinct fingerprint-bound
review mode, not an extra mandatory setup step for the stock bundle.

To have an enabled `octet-pi-compat` activate this machine's Pi setup instead of
one frozen import, configure the reviewed mirror opt-in once:

```bash
node configure.mjs --reviewed --from-pi --mirror \
  --output "$HOME/.octet/pi-import/octet-pi-compat"
# Review the listed factories and resources, then rerun the printed command,
# which binds the run to that review with --expected-fingerprint <sha256>.
octet --extension-dir "$HOME/.octet/pi-import" --enable-extension octet-pi-compat
```

Without `--expected-fingerprint`, the first command runs nothing: it prints
every factory and resource it would mirror plus the exact command to run. If a
factory cannot load on either route (for example one that needs its own
alternate-screen terminal), it is left out and the rest of the setup is mirrored;
a registration collision still needs your decision and refuses the mirror. Pass
`--strict` to refuse the whole mirror when any factory is unsupported. Excluded
factories are listed when you configure, recorded in the bridge, reported at
every start, and stay excluded until you configure again.

`--mirror` captures reviewed entrypoints, bounded literal-relative import hashes,
routes and static commands/tools/shortcuts/flags, and records the Pi agent directory.
New or changed executable sources/static registrations require fresh configuration
and review; startup never silently expands the executable grant. Resources are
rediscovered **read-only** at startup and activate their equivalents
through Octet's native machinery: the enabled Pi factories load through the
adapter, and Pi skills, prompt templates, themes, `keybindings.json`, the global
context file and the selected model become native session resources. Discovery
is bounded; missing, linked, oversized or pattern-filtered inputs are reported,
never guessed at, and packages are only used if they are already installed —
discovery never writes the Pi setup, and it never rewrites Octet configuration
(the generated mirror stays in the import directory you chose above).

Everything the mirror contributes is session state owned by the process that
enabled the extension, so disabling `octet-pi-compat` returns exactly to the
user's Octet-only setup, and re-enabling or `/reload` is idempotent. Mirror mode
runs the Pi setup's enabled factories with your OS permissions whenever the
extension starts, so it is the same explicit-review decision as `--from-pi`.
The mapping is item-by-item: Pi `settings.json` (theme, default
provider/model and `defaultThinkingLevel`, package/resource path lists), user
`extensions|skills|prompts|themes` directories, installed managed npm package
resources, `keybindings.json` and the global context file. Project `.pi` resources
require authoritative host workspace trust; it defaults to false, independently
of factory review. `ctx.isProjectTrusted()` separately applies Pi's plain-repository
rule to already enabled factories: a newly bound owner can report true without
native workspace trust when there are no trust-requiring `.pi` entries or
project/ancestor `.agents/skills` (excluding user-global `~/.agents/skills`).
Adding a resource can narrow this signal; removing one cannot silently restore it
within the same owner, and an explicit native trust revocation takes precedence.
A replacement owner reevaluates it. This conservative lifecycle behavior is not
identical to Pi's retained trust setting. Enabled factories may start repo tooling
such as language servers, which can execute project code. The signal does not
admit project resources, change native trust or grant tool permissions.
Scoped/versioned npm references resolve only to an existing
matching installed identity. Supported bounded exact/glob selectors and resource
empty lists retain their selection semantics; unsupported patterns are diagnosed
rather than broadened. Explicit invocation model/thinking choices win over these
session-only defaults; an unavailable default model warns once and changes
nothing, while a default thinking level the model lacks clamps silently to the
nearest supported level, as in Pi. Deliberate boundaries: Pi `models.json`
HTTP providers and managed git packages remain unsupported, and `auth.json`,
sessions and trust state are never read. Mirror mode refuses a
factory that needs a hook outside the advertised set instead of silently
leaving it inert.

`octet extension install octet-pi-compat` installs the adapter with its locked
npm dependencies. Run its
`~/.octet/extensions/octet-pi-compat/configure.mjs` with the same arguments above.
Keep the generated output separate from the installed bundle; don't overwrite
its integrity-checked files.

To select factories manually instead, replace `--from-pi` with absolute paths to
reviewed entrypoints.

The helper captures registrations and writes a manifest plus a bridge
configuration containing entrypoint hashes. It does **not** enable or trust the
extension, change HOME, or download extension packages. It refuses existing
configuration without `--overwrite`. Registrations must still match when the
host starts it; changed entrypoints require fresh review and configuration.
Transitive imports are not sandboxed or made immutable by an entrypoint hash.
Resource discovery is reserved only if a reviewed factory registered
`resources_discover` during capture. Ordinary factories do not require
`resource_paths_v1`; captured resource factories still refuse hosts without that
consumer. Late resource subscriptions require reconfiguration, not silent
activation. Capture alone does not qualify native resource loading.

Then trust that workspace and enable the generated extension:

```sh
octet --workspace-trusted --enable-extension octet-pi-compat
```

You can also start `octet --workspace-trusted` there and turn it on in
`/extensions`, which doesn't show a project's extensions until the workspace is
trusted. In safe mode it also needs [host authority](extensions.md).
`octet extension list` shows installed bundles only, not generated extensions.

Keep the Node package at its configured absolute path; the generated manifest
references it. Node dependencies are extension-local.

## Cached Pi chrome at first paint

Automatic mirroring learns a small, versioned chrome template after the live Pi
editor/footer render. On the next launch, or toggle-on, the admitted adapter's
validated template is installed before native painting starts; Node and factory
loading remain asynchronous. Editing stays native and submission waits for the
same hook gates described below. Once both cached placements have live frames,
including an intentionally empty frame, the renderer reveals them together rather
than clearing a slot when it opens. This permanently retires the template for that
activation. Closing a live editor/footer or a failed adapter startup also retires
it, even before the first frame. After `session_start` finishes its bounded
presentation join, the adapter publishes live chrome reconciliation, including
slots it never mounted or cleared before mounting. This retires any remaining
template; absent slots use native chrome rather than cached usage placeholders.
Clearing the footer restores the built-in footer; later renders and preference
updates never restore the startup template. Turning
Pi compatibility off and on starts a new activation.

The private `chrome-*.json` cache sits beside the adapter's compile cache
(`~/.cache/octet-pi-compat` by default). It retains structural editor borders,
padding/wrapping geometry, safe SGR palette styles and footer field templates.
Configured model/provider metadata can initialize those fields; numeric session
usage starts at zero until the live footer arrives. Drafts, session titles,
notifications, history and credentials are not saved. Unrecognized footer text
or decorated/non-facade editors are not cached as opaque screenshots.

Every read validates the schema, size, terminal geometry, workspace and native
trust/activation decision. Hashes cover Pi settings, keybindings, package locks
and versions, reviewed sources, discovered palettes and directory membership.
Edits during loading cannot bless old chrome with a new identity. A missing,
corrupt, over-budget or changed cache uses native chrome until live components
arrive. Explicit native theme overrides also keep native first paint. Disabling
Pi compatibility withdraws the template; a cache never grants extension authority.

Offline reproduction and frame evidence: `scripts/pi-eval/first_chrome.py` (see
"First chrome and early submission" in `scripts/pi-eval/README.md`).
These reduced synthetic fixtures do not qualify every installed footer/editor.

## Slow or stalled extensions

Automatic-mirror registration capture runs asynchronously without blocking the
native branded input frame. While the explicitly enabled adapter prepares and
attaches, the native input pump keeps typing in the draft and handles resize.
A validated cached chrome template can supply the first frame; without one,
first-frame readiness is not full extension-UI readiness. Enabling the adapter in
`/extensions` acknowledges the saved activation before rebuilding, then returns editable/cancellable native control
while factories attach. “Loading your Pi setup” stays visible until the idle
pump settles initialization; startup failures name the extension. Submission
still waits for its hooks, and disabling or closing retires pending activation.
With `OCTET_STARTUP_TRACE=1`, `extensions.toggle.acknowledged`,
`extensions.toggle.control-returned` and `extensions.hooks-settled` mark separate
boundaries in microseconds from the process trace origin. The last boundary
means initialization settled, not that a failed extension became ready; check
its startup diagnostics. These timings never include draft text.
**Continue without a provider** opens the native session and loads normally enabled,
admitted extensions, including their commands and UI. The current model and context
usage remain unavailable. Prompts and model-dependent operations stay disabled;
configuring or selecting a provider requires restarting with the displayed session
resume command before chatting.

Handlers on the ordered hook queue have callback-wait budgets. The default is
5 s per handler and 15 s across its chain. `input`, `before_agent_start` and
`session_start` have **no** budget, because Pi awaits them until the handler
settles: a handler that waits for a user answer still delivers its transform,
system-prompt replacement or status. The context phases use 2 s per handler and
4 s across their chain, resource discovery 4 s per handler and 4 s across its
chain, and tool-call guards 30 s per handler and 30 s total. The transport does
not end a prompt-phase wait on the extension's behalf: cancellation, owner
generations and process supervision do. Cancelled requests mark their outstanding
callbacks interrupted, so retained diagnostics cannot exhaust dispatcher capacity.
Those handlers are never replayed; an uncancelled user wait still has no deadline.
A handler that outlives its share keeps running but is no longer waited for. It
is named once in `[Extension issues]`, and later hooks skip it while it is still
busy. Once its callback settles, the handler can receive the next event even
while dispatcher completion telemetry awaits transport acknowledgement; telemetry
does not make a completed handler busy or suppress streaming observations.
A tool-call callback that throws, runs out of time or is still busy with an earlier
call blocks the tool, as a throwing handler does in Pi: the model is told which
extension couldn't check the call, and the turn continues. Open UI prompts are unbounded for every callback:
the user's answer time is excluded, and execution resumes with its remaining budget.

These budgets do not bound the whole request. Queueing, setup, transport and
tracked host operations can take additional time; a pending host operation can
hold the hook's flush after its callback returns. The adapter dispatcher records
last dispatch/completion times and in-flight callback kinds, and the host queries
that dispatcher through the negotiated status path. A responsive pipe worker is
not a liveness signal. Missing probes alone do not mark a legitimate input or UI
wait as stuck. Only an overdue bounded callback does: asynchronous callbacks are
detached; synchronously blocked JavaScript requires stopping that process generation.
Warnings name the extension and stage, and the turn continues without replaying
interrupted work. EOF/exit is reported separately as a disconnect with exit status
when available. Ordinary commands use a 30 s callback budget and tools 10 min.
A callback returning does not itself certify a host mutation. A later callback
timeout does not discard host-operation failures already recorded at the live
boundary, including failures from an earlier callback. A failure arriving after
that boundary settles cannot retroactively change its response. A prompt sent
while its extension hooks or Pi setup capture are still starting stays queued
until those owners settle, without a separate submission deadline. Escape or
Ctrl+C cancels that submission and preserves its draft without retiring startup;
Ctrl+D closes the session. Later input remains editable and Enter is latched
by the bounded native wait queue (one submitted prompt, with later text kept
as the next draft). Enter also latches before the initial session is bound;
Escape cancels it and restores the draft. No provider request bypasses `input` or
`before_agent_start` readiness. A factory's own setup (the work its default export does
before it returns) gets 10 s, and 20 s across all factories; one that is still
going is left out of the mirror, named in `[Extension issues]`, and tried again
the next time octet starts. A factory that throws during live load or reload is
marked failed and its registrations are removed. Skipped factories are grouped in
an error notice naming each extension and an action to take (check dependencies
and settings, or disable). This includes setup timeouts that discard a factory;
warnings describe degraded but still available features.
Sibling factories continue. Source-review and native authority
refusals stay authoritative; review-only capture remains strict for a lone factory.

To see which factory is slow, start octet with `OCTET_STARTUP_TRACE=1` and
redirect stderr, for example `OCTET_STARTUP_TRACE=1 octet 2>trace.txt`. Each
handler prints one line, such as
`octet-startup: pi-compat.handler elapsed=… event=session_start factory=pi-lens/dist/index.js took=99ms outcome=ok`
(`outcome` is `ok`, `failed`, `detached`, `late-settled`, `late-failed`,
`skipped-busy` or `skipped-budget`).

Explicit provider models retain their full `cost.tiers` rates. The highest
`inputTokensAbove` threshold strictly exceeded by input plus cache-read/write
tokens selects the request-wide tariff; native accounting preserves fractional
costs and the two-times-input rate for one-hour cache writes.

Reload after a forced adapter restart retains the latest complete native session
history for the replacement's `session_start`, before resource discovery runs.
Retired requests, append grants and transfer handles do not cross that boundary;
callbacks are not replayed. Harmless requests left behind by reload are recorded
in the extension diagnostic log, not shown as transcript warnings. If startup,
resource discovery or a model-response hook fails, the warning names the extension
and stage, explains what was skipped, and suggests `/reload` or updating/disabling
the extension. Responses continue and saved session history is retained. A genuine
failed startup still withholds that adapter's resources until a fresh reload.

Equivalent selected extension models rebind after a successful provider reload.
They also stay selected when the adapter crashes and octet restarts it; the
interrupted answer starts again on the new process and replaces any partial text.
If the adapter crashes while a tool runs, the turn goes on with the skills and prompts
already loaded, and octet discovers them again before the next turn.
An unrelated model's catalog update does not revoke the selected model's continuous
authority; selected declaration changes (including change-and-restore), authorization
revocation and owner retirement still fence the captured selection.

## Input hooks in headless modes

Print (`-p`, including JSON output) and plain modes run Pi `input` handlers in
order before template/skill expansion and `before_agent_start`. They report
`source: "interactive"`, as Pi's print path does. A transformation supplies the
subsequent handlers and prompt composition with its text/images; omitted images
are retained. Returning `action: "handled"` stops submission before saving a
user prompt or starting a provider request. A throwing input callback or malformed
transform is reported and skipped, leaving the last valid input for later handlers.
Native authority failures and cancellation still stop the operation. Coded callback
exceptions in `before_agent_start` are isolated in the same way. Malformed
`before_agent_start` replacements are skipped atomically; later handlers see the
last accepted prompt. Malformed `context_with_system`, tool-result and session-operation
replacements are also skipped atomically with an extension-and-stage warning; later
handlers continue and valid explicit vetoes still apply. Native replay, authority
and mutation-receipt checks remain authoritative.

The source checkout's `scripts/pi-eval/prompts.py` comparison loop checks these
paths against real Pi CLIs using isolated synthetic factories and a local
scripted provider. This is not full installed-setup qualification.

## Message observations

The adapter supplies Pi `message_start/update/end` payloads and run-local
`agent_end.messages` from the prompt, text stream and subscribed model-turn hooks.
Committed assistant/tool messages replace the partial observation before
`turn_end`; cancellation or a failed projection settles the streamed partial.
Message observers request the corresponding hooks. Final model/usage/cost/stop
facts come only from the assistant's linked persisted record, never aggregate
session usage or the currently selected model. Missing facts remain explicitly
unavailable. Exact tool-execution boundary parity remains incomplete; see the
[adapter contract](../extensions/octet-pi-compat/README.md#implemented-surface).
A complete, bounded OSC 777 desktop-notification write is translated to an
owner-fenced native notification intent. The host renderer emits it; terminal
support and OS delivery remain terminal-dependent. Other direct terminal control
writes stay refused.

## UI execution model

Pi components render inside the adapter, using selected pinned Pi TUI utilities
and a headless component/editor driver. A Pi `ui.custom()` mount settles the
Rust command after its first frame while preserving the JS handler's pending
promise until completion/dismissal. Rust composes cached styled frames via
[`remote_ui`](extensions/remote-ui.md), routes focused keys and host-captured
mouse gestures, and owns terminal resize/restoration. There is no second stdin
reader, terminal renderer, or synchronous render RPC.

Header/footer/widgets are distinct generic host placements. The original footer
receives secret-free host model/session/context snapshots instead of fabricated
usage or OAuth data. The host publishes secret-free OAuth provenance from its
actual authentication resolver (including Codex and subscription resolvers),
without reading or refreshing credentials. Unclassified dynamic resolvers still
refuse that query; endpoint names never establish authentication kind.
Unavailable capabilities fail explicitly. Footer git data finds ancestor repositories
and worktrees, reports `detached` for a detached HEAD, and refreshes its local
cache off the paint path, including discovering a repository created after the
footer opens. An explicit native branch snapshot (including `null`) remains
authoritative. Branch listener throws and promise rejections are isolated and
reported once per extension and footer stage, without exception text or stopping
other listeners or frames. Closing a footer during discovery skips its extension
factory so it cannot register timers after cleanup. Custom editor
state uses the host composer handoff rather than a separate agent input loop.
Every custom editor occupies the composer slot, leaving native transcript,
chrome and the single slash popup visible. `Ctrl+G` rescues only explicit fullscreen
views; it never unmounts an editor. `Ctrl+D` remains host-owned shutdown.
`onTerminalInput` listeners run after native reserved actions, the open slash popup
and native search-query ownership, but before the slot editor, in registration
order over the raw terminal spelling. They may consume or replace one event. The
host waits for a slow listener with input held in order, as Pi does. Only a
chain that has not answered after 1 s is treated as hung: its listener is
latched off with one warning and the held input is delivered unchanged, because
Pi would block typing indefinitely. This per-key deadline remains active with
dispatcher supervision; terminal listeners are separate from unbounded prompt
`input` hooks and user dialogs. Input past the 256-byte wire bound bypasses the chain. Editor
submissions use native idle/busy admission; refusals preserve component paste and
undo state. The adapter's `Editor` and `CustomEditor` share a native-backed
facade: sexy-tui-rs owns editing state, caret, undo/history/paste recovery and
autocomplete state. Before paint, native operations publish a bounded read-only
observation. Rendering, including getters reached during paint, uses only that
local observation and never waits for host I/O. JS supplies presentation and
callback hooks, not a second editing engine. Registry argument menus use the bound
native caret and mount/handle/revision/owner fences; Up/Down and Tab stay host-owned.
The 193 immutable Pi 1.0.2 Editor/history cases and separate ownership guard pass
against the compiled production Rust service. Real App/adapter tests separately
qualify admission and custom-editor registry completion/clear/retirement.
Opening `/extensions` or another native panel keeps the same custom editor mounted.
Input already issued to that editor finishes checkpointing its draft and caret
without taking focus from the panel. Buffered composer events wait until the panel
closes, then resume in order; panel input never reaches the hidden editor. Unchanged
no-op/release receipts remain read-only. Unsolicited draft changes still require
composer focus; newer native revisions and stale owner, mount, input or checkpoint
identities are rejected. Closing the panel lets the same component continue editing
without replaying already acknowledged input.

Raw extension terminal writes are not allowed into frames. The adapter recognizes
allowlisted mouse-mode writes as capture intent and bounded complete OSC 777
writes as desktop-notification intent, both subject to host refusal. Do not use unrelated Pi terminal patches, private session internals, or
session-file writers as compatibility assumptions.

<a id="installed-pi-fallback-experimental-opt-in"></a>

## Installed-Pi fallback (experimental)

`--from-pi --reviewed` authorizes automatic fallback during setup and records a
route for each accepted factory. Manual entrypoint setup still defaults to the
emulated path. Its `pi_compat_fallback_eligible` diagnostic names missing Pi
exports; explicitly selected `--pi-runtime installed` or
`"pi_runtime": "installed"` remains available for reviewed manual configurations.
Managed Pi 1.0.2 through 1.x is accepted.

This runs code from your installed Pi (`@earendil-works/pi-coding-agent`,
`pi-agent-core`, `pi-ai` and `pi-tui`) inside the extension process:

- Pi's built-in tool factories run commands and file reads/writes in that
  process, outside Octet's per-command tool policy, other extensions'
  `tool_call` hooks, output spill and process-group supervision.
- Importing Pi installs process-wide signal handlers, an HTTP dispatcher and
  `fs` patches in that process.
- Octet still owns the `pi` API object, sessions, model calls, settings and the
  terminal. Pi functions that would start Pi sessions or agents, call models,
  read credentials, write Pi config or trust, start MCP servers, or own the
  terminal or clipboard are refused, as are names Octet has not classified.
- A missing Pi install, or an unrecognized version, fails loudly; nothing
  downloads or switches Pi versions silently.

## Qualification and reproduction

The [reduced long-session probe](../scripts/fixtures/pi-reference/README.md#reduced-long-session-crash-probe)
checks the pinned Pi 1.5.0 session oracle and routed adapter snapshots with
isolated offline fixtures. It retains observed host/child exits and signals,
stderr tails, RSS/heap observations and snapshot transitions, including recovery
after cancellation. These checks are separate from version admission and the
API inventory; full-inventory acceptance on the owner's real setup is **NOT RUN**.

Reduced real-App qualification (`cargo test -p octet-coding-agent --lib
native_pi_qualification --profile ci-test --locked`) also exercises ordered tool
argument/result hooks, coded input faults, malformed context rollback, copied
history mutation, final wire payload hooks, and a later successful provider turn.
A held loopback SSE response sends real text before a barrier injects Escape or
Ctrl+D. Cancellation completes without releasing the response; a later turn still
works. A never-settling Pi shutdown handler cannot trap native exit, and the
adapter and its spawned child stop. The routed transport corpus separately rejects
foreign-owner snapshots before reading their bytes and accepts the next live-owner
invocation. These are offline reduced-fixture checks, not attended terminal or
full-inventory acceptance.

Intentional boundaries stay visible: callback-initiated root `ctx.abort()` reports
`unsupported_feature` (no negotiated root-run abort contract); native Escape and
Ctrl+D retain authority. Native shutdown bounds Pi's awaited shutdown callback to
preserve terminal/process cleanup. These checks do not turn API admission or
interface inventory into behavioral qualification of every installed package.

The automated adapter suite uses a synthetic host. A run with all four original
entrypoints explicitly supplied passed **22 tests, zero skips**, including Doom
WASM animation/resume, drawing mouse export, owner-retained powerline snapshots,
and rainbow-editor animation. Synthetic-host results alone do **not** establish
terminal painting. A separate actual octet binary/PTY run passed unchanged Doom,
drawing, the powerline footer, and terminal restoration on macOS. That run is a
one-off acceptance, not a retained timing or speed comparison.

Historical rainbow-editor probes verified paced/burst recovery through Ctrl+G
retirement before the composer-slot architecture. They do not qualify the current
editor contract: Ctrl+G now retains the slot. Use `scripts/test-pi-composer-slot.py`
with reviewed unchanged footer/custom-editor factories to check one draft, one
native slash popup, Ctrl+G retention, native clear, resize and Ctrl+D restoration.
Arbitrary editor overrides and the wider extension corpus remain unqualified.
The bounded native Editor corpus is independently reproduced using the
[test-peer instructions](../extensions/octet-pi-compat/test/pi-v1.0.2/README.md);
its pure `wordWrapLine` cases are library evidence, not native wrapping proof.

The Pi bridge withholds `modelRegistry.getApiKeyAndHeaders` by default. Configure
with `--provider-credentials` only after reviewing the loaded factories and imports;
the generated capability is negotiated explicitly, and the host resolves each
request against exactly one native provider/model. Values are returned only to the
requesting factory and omitted from status/diagnostics. OAuth request signers that
cannot be represented as Pi key/header results remain refused. Separately
negotiated native-provider overrides inherit native model identity and delegate
through the current host client without disclosing its credentials. That seam is
not a blanket qualification of OAuth-dependent package behavior.
See the [adapter README](../extensions/octet-pi-compat/README.md) for configuration
and security limits.

```bash
export CARGO_TARGET_DIR=/absolute/existing-target
CARGO_PROFILE_DEV_DEBUG=0 cargo build -p octet-coding-agent --example native-editor-test-host --locked -j3
node --test extensions/octet-pi-compat/test/adapter.test.mjs
# Original-factory tests require explicitly reviewed local paths:
PI_DOOM_PATH=/absolute/pi-doom/src/index.ts \
PI_DOOM_WAD=/absolute/pi-doom/doom1.wad \
PI_DRAW_PATH=/absolute/draw.ts \
PI_FOOTER_PATH=/absolute/powerline-footer/index.ts \
PI_RAINBOW_PATH=/absolute/rainbow-editor.ts \
node --test extensions/octet-pi-compat/test/*.test.mjs
python3 scripts/test-pi-compat-pty.py --help
# Actual native UI acceptance (review the original sources/assets first):
python3 -B scripts/test-pi-compat-pty.py /absolute/path/to/octet \
  --doom /absolute/pi-doom/src/index.ts \
  --draw /absolute/draw.ts \
  --footer /absolute/powerline-footer/index.ts \
  --capture /absolute/native-ui.pty
```

Without those environment variables, original-factory probes skip; the suite
never searches HOME or developer temporary directories for executable factories.

The PTY script creates an isolated HOME/workspace, installs only supplied reviewed
entrypoints, and uses an offline model (no inference/credentials). Available
probes cover original `pi-doom`, Ben Vinegar's `/draw`, the installed powerline
footer, and Pi's example rainbow editor. It tests rendering/input/resize/rescue
and terminal restoration, not full Pi API parity. Editor acceptance runs
separately. `--pi-cli /absolute/pi/dist/cli.js` adds repeated
spawn-to-first-synchronized-frame measurements
for comparison; this is a startup metric, **not** an inference or throughput
benchmark. Consult the recorded test output for which probes actually passed.

The originals and their assets are not bundled into octet. Install them
separately and preserve their upstream [licenses and
notices](../THIRD_PARTY_NOTICES.md). Doom declares GPL-2.0; its WAD has separate
terms.

## Real-package matrix (recorded 2026-10-06)

A compatibility matrix ran 34 published Pi packages against the merged 0.9.0
candidate adapter with isolated CLI configuration and a scratch workspace (the
user's `~/.octet` was never modified). The recorded classification:

| Result | Packages | Meaning |
| --- | --- | --- |
| pass | 7 | the factory loaded and a real command or tool executed in the TUI or a headless run |
| blocked by an Octet defect | 12 | the package exposed an Octet-side defect, for example a refused completion registration, an adapter process exit, or a provider-context projection refusal |
| blocked by prerequisites | 11 | the package needed a language server, extra runtime, VCS checkout, or an installed Pi that the test machine did not have |
| not an extension factory | 4 | the package ships resources only (themes, skills or prompts) |

The matrix is a bounded sample, not a parity claim. It was recorded before the
adapter shim and crash repairs that landed later in the candidate, so some rows
may already be repaired; the matrix has not been re-run. Recorded failures
include a refused completion registration, an `extension stdout closed` adapter
exit in `pi-mcp-adapter`, a PTY footer timeout in `pi-powerline-footer`, and
`session_append_process_retired` during provider-context preparation in
`pi-web-access`.
