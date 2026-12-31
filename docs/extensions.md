# Executable extensions

Extensions run as subprocesses over JSON-RPC. The optional Pi adapter implements
the reviewed subset of **Pi 1.12's public extension API** that the
[27-row ledger](pi-extension-api.md) records; Pi defines that API's semantics,
and rows the adapter does not implement are marked partial or missing there. The
adapter is not a general Pi runtime. Third-party package internals, the Pi CLI
and child SDK are not compatibility targets. Rust owns agent execution,
sessions, policy, persistence and the terminal; domain integrations remain
optional.

Write new process extensions against **API `0.4`**, the current working-tree
version. It uses the feature-negotiated JSON-RPC wire retained from API `0.2`.
API `0.3` remains supported on its distinct canonical wire, and API `0.1` stays
frozen. What an extension can actually use depends on its exact manifest
selection, the host's offers and the frontend bindings, not on the API number
alone.

The [hand-maintained 0.4 reference](extensions/API-0.4-REFERENCE.md) keeps the
current version policy, feature negotiation and independently owned data shapes. The [feature-negotiated wire
reference](extensions/PROTOCOL-REFERENCE.md) keeps commands, hooks, status,
presentation, dynamic tools, artifacts, `agent_sessions`, approvals and the
other existing low-level services. Those contracts and their safety and
conformance tests stay live, but their breadth isn't an obligation to expose
every service in the coding product.

A manifest can declare options without running extension code. This is a
**manifest fragment, not a runnable extension**:

```toml
api_version = "0.4"

[contributes]
flags = [
  { name = "index-enabled", type = "boolean", default = true },
  { name = "index-root", type = "string", default = "." },
  { name = "index-limit", type = "integer", default = 500 },
]
```

The host resolves these options before startup and passes their values in
`initialize.params.flag_values` (the hand-maintained 0.4
[`InitializeFlagValue`](extensions/API-0.4-REFERENCE.md#initializeflagvalue)
shape). The rules are under [CLI flags](#api-04-cli-flags).

## Bounded authoring path

This guide mixes two kinds of extension work. **First-party** material — the
octet SDK, generated bindings and the shipped bundles listed in
`extensions/release-catalog.txt` — is built
and tested with octet. **Community compatibility** material — the Pi factories loaded by the optional
first-party adapter, retained legacy API examples and generic single-file
helpers — has its own compatibility boundaries. The 0.10.10 release catalog
includes the Pi adapter; see [Pi compatibility](pi-compatibility.md) for setup.

Start with the [build, install and maintenance quickstart](extensions/QUICKSTART.md)
for single-file Python/JS/TS tools, narrow Rust/C/C++ helpers, reviewed local
packages, explicit activation, lifecycle tests and whole-closure upgrades.

Use the [Python API `0.4` process
recipe](../sdk/python/README.md#minimal-api-04-tool) for a local tool. The SDK
handles framing, negotiated scheduling, cancellation and shutdown, so implement
only the contributions you need. It's a source recipe for the **octet 0.10.10 source SDK**: the
SDK is installed from source, not from a published registry.

An authoring smoke check covers discovery and explicit enablement, exact
negotiation, one real tool call, cooperative cancellation and clean shutdown.
Run the generated-contract, SDK and conformance checks for the wire you
selected.

<details>
<summary>The retained 0.3 example, and the compaction hook</summary>

The retained [ordinary-process API `0.3`
example](../examples/extensions/api-v03-minimal/README.md) uses only Python's
standard library and exercises canonical negotiation, an `echo` tool,
cancellation and shutdown. Its source manifest pins octet `0.8.0`, extension
version `0.1.0` and API `0.3`. Updating the host pin doesn't translate its wire
or establish publication, so don't retag it as `0.4`. The generated
`octet_extension.api_v03` and [TypeScript bindings](../sdk/typescript/README.md)
stay live contract implementations, not complete process runtimes. [Earlier
examples](../examples/README.md#legacy-extension-examples) keep their exact API
versions.

For a host-owned replacement of local compaction (not a model-callable tool),
see the source [octet-snap-compact
extension](../extensions/octet-snap-compact/README.md). API `0.4` offers its
`compaction_strategy` feature only to manifests declaring
`hooks = ["compaction_strategy"]`. The hook receives `{model_id, text}` in
`hook/run` batches and returns `{compaction_frames: [base64_png, ...]}`. The
host selects it only for vision models, keeps the checkpoint, and refuses
malformed, partial, oversized or over-budget renderings before committing. No
other API version negotiates this replacement hook.

</details>

## Tool composition

The optional first-party [octet-codemode](../extensions/octet-codemode/README.md)
bundle is one Rust executable embedding Pi's pinned offline QuickJS/WASM runtime,
so it needs **no Node.js and no Python**. It adds single-shot JavaScript
batching/chaining/filtering of the host's existing tools, not a new model, shell,
filesystem or network authority. Scripts run in a fresh isolated Wasmi store per
script inside a warm runner, so nothing survives between scripts; the trusted
launcher remains an ordinary OS process subject to the extension trust rules
below. An installed bundle starts directly; a source checkout either has a build
or builds the crate once with `cargo --locked --release`.

Enable explicitly with `--enable-extension octet-codemode`. Startup flags
`--codemode-mode on|only` and `--codemode-inline-budget 0..16000` control
presentation, not policy. The default `on` preserves ordinary direct tools;
`only` keeps them in a separate frozen nested registry. Excluded/disabled tools
stay unavailable in either mode. `/codemode status` and the menu are read-only
help surfaces.

Embedders opt into the generic API `0.4` `tool_composition_v1` service through
`ExtensionRuntimeConfig.tool_composition`; it defaults false. The coding host
offers it to enabled trusted API `0.4` processes. The host binds dispatch only
to live model-tool parents, preserving schema validation, effects, approvals,
hooks, cancellation, session budgets, private durable receipts and branch-store
ancestry. Commands, hooks, stale/foreign parents and recursive compositions
cannot use it. See the [wire contract](extensions/PROTOCOL-REFERENCE.md#225-compositioncontext-compositioncall-compositionstore-api-04-feature-tool_composition_v1)
for declarations, limits and secure oversized JSON transport.

## Kernel boundary

The host owns model conversations, sessions and tool-result persistence,
permissions and approvals, process supervision and cleanup, and resource limits.
Extensions own domain behavior such as MCP, search, browser use, LSP or subagent
orchestration. A generic host service doesn't mean a capability package ships,
or that its domain joins the kernel.

Executable extensions run with your OS authority. Capability declarations are
consent metadata, **not a sandbox**. Message, queue, request, concurrency,
artifact, shutdown and process-tree bounds don't isolate CPU, memory, file
descriptors or PIDs. For full-access work, add OS-level isolation.

**Capability declarations decide which services the host routes and which requests
the extension may make; they do not confine the process. OS-level enforcement is
future work.**

**Executable extensions are disabled by default, including installed bundles.**
Discovery never runs code. **Full access (`unsafe_host`, the default) trusts
selected extensions implicitly, but never enables them.** An explicitly enabled
extension can start without an extra authority grant, subject to the
`--no-process` and `--no-shell` capability gate and the existing source,
compatibility and integrity checks. This implicit authority is calculated for
the current policy, and never writes a persistent grant back into config.

`--safe-mode` (and other controlled policies) removes implicit host authority.
An **enabled extension with an explicit source-bound grant can start even in
safe mode**, and an ungranted one stays stopped. A grant lets its code run as a
host process with your OS permissions **outside the tool-effect broker**. Safe
mode still governs brokered tool effects, but it isn't an OS sandbox for the
extension, so use OS-level isolation for untrusted work. [Native-host protocol
1](sdk.md) is a separate embedding interface. It discovers extensions and never
starts them.

## Layout and discovery

Each direct child directory holds an `extension.toml`, and the directory name
must match the manifest `name`:

```text
.octet/extensions/workspace-index/extension.toml
~/.octet/extensions/workspace-index/extension.toml
```

Precedence is global, then trusted project, then explicit `--extension-dir`
directories in command-line order. Later wins by directory name. Project
resources are ignored until the workspace is trusted. On/off and host authority
stay separate. Full-access implicit authority applies to the selected, validated
source, without changing discovery precedence or enabling other installed
extensions. For example, with a reviewed bundle installed:

```sh
octet --enable-extension octet-web-search
```

`--enable-extension NAME` is the same as choosing Enable in `/extensions`: it
adds `NAME` to `enabled_extensions` in user config, so the extension stays on
for later launches and the menu (and `/reload`) can still turn it off or turn
others on. When a trusted project config or `OCTET_EXTENSIONS` sets the
activation list, or user config can't be written, the flag applies to that
invocation only and the menu can't change activation.
`--trust-extension NAME` grants host authority to the selected source for this
invocation, even in safe mode, and doesn't turn the extension on. An explicit
`--extension-dir` grants host authority for that invocation without an extra
flag, but doesn't enable the extension. `trusted_extensions` is the existing
user-config list of **persistent host authority grants**: a bare name applies
only under `~/.octet/extensions`, while `NAME@/absolute/path/extension.toml`
grants one exact project or other source. A same-named project shadow never
inherits a global grant, and the workspace must be trusted first. Revoking an
explicit grant doesn't override full-access implicit authority.

A trusted project config can suggest `enabled_extensions` but can't create a
persistent trust grant. Persistent trust comes from user config or
`OCTET_TRUSTED_EXTENSIONS`, never from that project suggestion.

`/extensions status` shows what's discovered, enabled, trusted and running.
`/extensions` shows On/off and Host authority per row and offers Grant and
Revoke. Enabling an ungranted extension under safe mode prompts for host
authority, and an off extension never starts, even with authority. Config
examples, manifest reads, diagnostics and resolver APIs are in the [discovery
and trust reference](extensions/legacy-authoring.md#layout-and-discovery).

## Manifest

Select `api_version = "0.4"` exactly. An extension's own `version` doesn't
select the wire. Current source uses `octet_version`, `requires_octet`,
`OCTET_*` and `octet_extension`, with no aliases for earlier first-party wire
names or imports. The local host, Python/TypeScript source SDKs and the six
executable bundles have distribution version **0.10.10** (the independent Rust
SDK remains 0.8.2). That doesn't select an extension API or publish SDK registries.
Use the version-matched bundle published with the release, or an explicit local
archive. See [installation](installation.md) and the [release notes](releases/v0.10.10.md).

Installation and discovery of Pi are inert. Enabling the stock bridge automatically
mirrors/runs enabled Pi factories with OS permissions. It does not silently opt
into native credential disclosure or disable independent native TOML appearance.
The [27-row ledger](pi-extension-api.md) remains the partial compatibility contract.

Declare the entrypoint and the tools you actually supply. Return the complete
tool and command catalogs and the selected protocol features from
[`initialize`](extensions/PROTOCOL-REFERENCE.md#11-initialize), and select only
features the host actually offers. The canonical API `0.3` `contract`
negotiation is different, so don't copy it into a `0.4` process. The [retained
manifest reference](extensions/legacy-authoring.md#manifest) keeps earlier
examples and shared host operations, not a license to retag their
implementations.

`requires_octet` is optional for an unpackaged local extension, enforced when
present, and mandatory for an installed bundle. See [compatibility](#compatibility).
Installing never enables, records a trust grant, starts or runs setup code.
Full-access trust is a runtime policy, not an installer side effect. See [bundle
validation and
commands](extensions/legacy-authoring.md#installable-extension-bundles).
Published-catalog examples need matching published assets, so use a reviewed
source or local archive when matching publication hasn't been verified.

<a id="api-03-cli-flags"></a>

### API `0.4` CLI flags

Each `[contributes].flags` entry needs a globally visible `name`, an exact
`type` and a typed `default`. Types are `boolean`, `string` and `integer`. A
`description` is optional short plain text.

- Booleans accept `--index-enabled` and `--no-index-enabled`. Strings and
  integers take one value: `--index-root src`, `--index-limit 1000`.
- Integers are signed portable JSON integers. Names are at most 64 bytes: a
  lowercase letter first, then lowercase letters, digits or hyphens. Defaults
  and supplied strings are bounded. Each extension can declare at most 64 flags.
- Unknown fields, duplicates, invalid identifiers, unsupported types, wrong
  default types and oversized values fail manifest validation.
- The host reads only validated metadata and never starts or imports an
  extension to find options. Flags register only for selected, enabled, trusted
  extensions. A collision with a built-in option, another selected extension or
  a generated boolean inverse rejects the invocation before startup.
- Flags show in `octet --help` for ordinary no-subcommand startup.
  Authentication, package, migration and other early-exit paths keep their
  static parsing.
- All values, including omitted defaults, go to `initialize.params.flag_values`
  as a sorted `{name, value}` list.

API `0.1` manifests can't declare these flags. Supported later manifests keep
their selected initialization wires. Declaring a flag doesn't run third-party
code or imply Pi `registerFlag` compatibility.

## Compatibility

octet reads two declarations before it starts any extension code: the wire an
extension speaks (`api_version`) and the octet versions it runs on
(`requires_octet`). A refusal names what the extension asks for and which octet
this is.

### What stays the same

While an API version is supported, its methods, required fields and feature
names keep their meaning and don't disappear. Any release may add optional
features, fields and limits. An extension selects the features it uses, ignores
whatever else it is offered, and doesn't rely on the wording of errors, on
timing or on undocumented behavior.

### Which octet runs which extension

| Extension | `requires_octet` | Runs on |
| --- | --- | --- |
| Official bundle, from 0.10.11 | `>=X.Y.Z, <X.(Y+2).0` | the octet it ships with, through the next minor series |
| Official bundle, up to 0.10.10 | `=X.Y.Z` | that octet only |
| Any other bundle | a version or range that includes the octet installing it | what its author tested |
| Unpackaged local extension | optional | what it names, or any octet that supports its API version |

A 0.10.11 bundle, for example, declares `>=0.10.11, <0.12.0`: it runs on later
0.10 releases and on all of 0.11. `octet update` still brings official bundles
up to date with octet; the range keeps them working when that part can't finish.

### Retiring support

An API version is retired in a minor release, never in a patch release. The
minor series before it still runs the extensions that use it, with a warning
that names the extension and the release that stops running it. The changelog
lists the retirement under Breaking Changes. None is scheduled.

### Changing these rules

A change that breaks a guarantee here needs a new API version or a retirement as
above, the maintainer's explicit approval, and its own changelog entry. CI runs
the bundles of the latest published release on the new octet
(`scripts/check-bundle-compat.py`), so a break shows up before a release does.

### The Pi baseline

The Pi adapter follows the Pi release that [Pi compatibility](pi-compatibility.md)
names, and accepts the installed Pi versions listed there. Moving that baseline
is a change of its own: it records what is newly supported, deliberately
different or missing, reruns the conformance suite and says so in the changelog.
It is never a side effect of a dependency update.

## Transport contract

API `0.4` uses UTF-8 JSON-RPC, one compact object per line, with stdout reserved
for protocol and bounded diagnostics on stderr. Initialization negotiates a
`protocol` feature list and a concurrency bound, not the canonical `contract`
object. See the [wire reference](extensions/PROTOCOL-REFERENCE.md) for exact
messages, feature dependencies, request and owner correlation, and limits.
Dynamic tools used by MCP, `agent_sessions` used by subagents, and command,
status and presentation surfaces stay available subject to their existing host
gates. A documented approval or secret broker isn't automatically offered by a
host.

### Encoded provider pipeline hooks (API `0.4`)

When a host offers and the extension negotiates `pipeline_hooks_v1`, the declared
`before_provider_request`, `before_provider_headers` and `after_provider_response`
hooks run at the actual encoded HTTP boundaries. Their `hook/run` result is an
object: `provider_payload` may replace the request body with a JSON object or
array; `provider_headers` is a patch whose values are strings, arrays of strings,
or null (delete). Omitted or null replacement fields mean no change. A payload
hook cannot return a header patch, a header hook cannot return a payload, and a
response observer cannot transform either. The host still validates header names,
values, limits and reserved headers. For example, a JSON-RPC result containing
`{"provider_headers":{"x-example":17}}` is valid JSON but not a valid hook
reply.

A provider hook never blocks the request by failing. If the extension is not
running, times out, reports an error or returns an invalid reply, octet skips
that extension's change, sends the request without it and shows a warning that
names the extension and hook stage. This matches Pi, where a throwing
`before_provider_*` handler is reported and the request continues. Only an
explicit veto (`{"disposition":{"action":"deny","reason":"..."}}`) stops the
request, and the error names the extension, the stage and its reason. Prompt
bodies, headers and remote exception text are never shown. A process may host
multiple Pi factories, so the warning names the process, not the individual
factory. If a warning repeats, check `/extensions status` and update or
disable the named extension.

The Pi bridge applies Pi's own semantics before replying: header values set to
numbers or booleans are sent as strings, as `fetch` would; header names are
case-insensitive and the last assignment wins; a header `fetch` would reject is
dropped with a warning; payload replacements are encoded like
`JSON.stringify`, so `undefined` members disappear and dates become strings.

### Typed values, native resources and immutable bulk (API `0.4`)

The [Python](../sdk/python/README.md) and [Rust](../sdk/rust/README.md) SDKs
support generated typed JSON inputs/outputs, explicit model-facing text and
validated diagnostics. Native objects opt into `resource_refs_v1` plus
`operation_descriptors_v1`: the extension keeps the object while the host
mediates opaque ResourceRefs, exact nominal types, exclusive admission and
explicit cleanup. Ordinary tools, including Pi tools, need no annotations.

Hosts may opt into bounded applicable-operation discovery and lazy model-schema
projection without changing their full registered/active catalogs. Configured
`bulk_objects_v1` storage transports numerical bytes through immutable verified
`local-file.v1` snapshots; model results contain only BlobRefs and summaries.
ResourceRefs do not survive owner/generation/host retirement. Durable blobs
require explicit host retention/recovery; transport tickets and locators are
never durable domain data.

See the [wire methods](extensions/PROTOCOL-REFERENCE.md#226-native-resource-lifecycle-api-04),
[approved contract](design/extension-values-v1.md) and
[required conformance cases](design/extension-values-v1-conformance.md).
Implementation is not a full conformance or Pi compatibility claim; actual
SPICE execution additionally requires `ngspice`. These services do not sandbox
a trusted subprocess's operating-system access.

### Run-scoped system prompt reads (API `0.4`)

`run_system_prompt_read_v1` requires `system_prompt_read` and is offered only
with `capabilities.system_prompt = true`. At run admission the host binds the
Agent's current composed system prompt to its exact session owner, process
instance and generation. This immutable run value remains readable while the
run mutably borrows the Agent; no frontend event pump or prior host snapshot
supplies the text.

The host sends `context/system_prompt_scope` with `{resource_owner, scope}` and
adds `context.system_prompt_scope` to subsequent owner-bound requests during
that run. Read with `context/system_prompt` using
`{parent_request_id, resource_owner, scope}`; the result is `{text}`. A request
callback keeps its actual live parent. A read-only lifecycle observer uses
`parent_request_id: 0`, its genuine issued owner and the native run scope;
this does not create request, mutation or session-leaf authority.

Cancellation, stream drop, completion, owner retirement and process replacement
invalidate the scope. A stale, foreign or unnegotiated scope is refused, never
rerouted to a newer run or the idle frontend. Text is limited to 262,144 UTF-8
bytes and may not contain NUL; empty text is valid and over-bound text is never
truncated. Without a scope, the existing live frontend disclosure service is
unchanged.

### Tool prompt metadata (API `0.4`)

The optional `tool_prompt_metadata_v1` feature carries presentation metadata in
initialized and dynamically registered tool definitions:

```json
{"name":"inspect","description":"Inspect a project","parameters":{"type":"object"},"prompt_snippet":"Inspect project structure","prompt_guidelines":["Report only verified findings"]}
```

`prompt_snippet` is optional; `prompt_guidelines` defaults to an empty array.
Each string is limited to 1,024 UTF-8 bytes, with at most 16 guidelines per tool.
Newline and tab are allowed; other C0/C1 controls are rejected. Metadata also
counts toward the existing aggregate catalog byte budget. A snippet or nonempty
guidelines array requires this negotiated feature on API `0.4`; older wires are
unchanged.

The Agent includes explicit metadata only from its model-visible, policy-filtered
active tool snapshot. Guidelines work without a snippet. Empty/whitespace-only
contributions add nothing. The section retains the Agent's existing byte/count
bounds and is frozen for that run, just like the system prefix; changes take
effect on the next run. Tool-free runs omit it. Ordinary tools without metadata
retain their existing behavior, including the default-disabled legacy built-in
prompt section. Embedders assembling their own prompts can read the owned
`Tool::prompt_metadata()` contribution. Metadata never changes effects,
authorization, schemas, handlers, or active-tool selection.

The Pi adapter maps `promptSnippet`/`promptGuidelines` to these fields. This is
one binding, not a full Pi compatibility claim.

### Child tool delegation (API `0.4`)

The optional `tool_delegation_v1` feature lets an extension-owned tool declare a
`delegation` object in its definition:

```json
{"name":"find","description":"Search the project index","parameters":{"type":"object"},"delegation":{"child":true}}
```

`child` lets the host admit that tool into a depth-one extension child's scope;
it defaults to false and an unknown member is rejected. The declaration carries
no authority: the child inherits the parent's sandbox, effect broker, approval
policy and extension policy, so a delegated tool never exceeds what the parent
session may already do, and a child still never receives collaboration tools. A
child tool scope is therefore the host's standard child tools (`read`, `edit`,
`write`, `bash`) plus any tool the parent publishes whose owner declared
`child`. The declaration requires the negotiated feature on API `0.4`; tool
definitions without it are unchanged.

The read-only boundary of a child scope is host-owned and fail-safe: only the
host's own read-only builtin (`read`) counts, and any other name — every
extension-owned tool included — is not read-only, whatever an extension declares
about it. An extension that replaces a builtin under the same name is not
read-only either.

### Autocomplete edits (API `0.4`)

The optional `autocomplete_edit_v1` profile requires negotiated `autocomplete`
and uses the existing `ui/autocomplete/complete` RPC, not a new editor service.
Choices may include `replace_after_bytes` (additional original bytes after the
cursor to replace, absent = zero, at most 262,144) and `cursor_offset_bytes`
(cursor within the inserted value, absent = its UTF-8 byte length). Both are
optional `u32` fields; explicit null or any unnegotiated presence, including
zero, is invalid. Prefix/value may contain LF, TAB and CR under this profile;
labels/descriptions remain control-free. Each string stays within 1,024 UTF-8
bytes and each response within 32 items.

The host validates the exact snapshot, UTF-8 edit range and resulting editor
budget at response, display and explicit acceptance. Live provider instance,
generation, session/resource owner and text/cursor/revision/focus fences prevent
stale edits or fallback into a new draft. The native editor also requires
representable grapheme boundaries: it refuses an incompatible edit/cursor
rather than silently moving the requested cursor. See the [wire profile and
example](extensions/PROTOCOL-REFERENCE.md#autocomplete-edit-v1). This documents
the native contract, not Pi adapter support, full parity or completed feature
qualification.

### Retained canonical API `0.3` wire

Use UTF-8 canonical JSON followed by exactly one LF, with stdout for protocol
only and bounded diagnostics on stderr. API `0.3` framing is stricter than
ordinary JSON lines: duplicate keys, unknown envelope fields, noncanonical
whitespace and escapes, malformed surrogates, nonportable numbers and excessive
depth are rejected before dispatch. The frame limit excludes the LF. A frame at
the limit is accepted, and one byte over ends the stream. After initialization,
the negotiated limits replace the offered ones, in both directions, atomically.

Build against the retained 0.3 schema (`protocol/extension-api-v0.3.schema.json`)
and [generated bindings](../sdk/typescript/README.md#retained-canonical-api-03-bindings),
not a feature-negotiated JSON example. They define the canonical envelopes,
offer/selection, bounds, capabilities, methods, exact error pairs and model
records. The [0.4 reference](extensions/API-0.4-REFERENCE.md) deliberately does
not describe those as the current wire.

<details>
<summary>What's deferred on the 0.3 wire</summary>

On this canonical wire, only foundation methods and capabilities can be
negotiated, and optional services can be omitted when the host can't bind them
safely. `dynamic_tools`, `tools/register`, `tools/unregister` and
`context/collect` are deferred **on API `0.3`**, not removed from the
feature-negotiated API `0.2` and `0.4` wire. `ContentPart` has foundation text,
with image and audio variants deferred. Legacy artifact, progress, command,
presentation, secret and child-session methods aren't implicit API `0.3`
capabilities.

The schema also defines optional migration, provider catalog, auth and stream,
and session-lifecycle services. A declaration in the schema doesn't prove a
particular product host offers the service. An ambiguous provider acceptance on
these extension services never allows automatic replay, and the separate
host-qualified Codex local-function inference exception doesn't qualify an
extension provider or its effects. Authorization uses opaque host-policy leases,
not credentials or URLs in protocol fields. The generated models and the host
offer are exact.

</details>

## Lifecycle and reload

The host stays responsible for cleanup and persistence. Cancellation is
cooperative, not rollback, and ambiguous unsafe work isn't replayed. Keep
terminal disposition and generation ownership. Don't infer success from a lost
connection. The [host lifecycle
reference](extensions/legacy-authoring.md#lifecycle-and-reload) covers
candidate-first reload, bounded drain, shutdown and supervised restart. Its
legacy observational methods aren't API `0.3` methods.

Provider-context preparation skips an extension whose append process is stopped
or draining and warns with the extension's name. The prompt continues without
that callback's projection. Once the process restarts, new callbacks bind fresh
append authority to the current generation; completed callbacks and durable
entries are never replayed. Owner, namespace, persistence and stale-grant
refusals still protect the session.

### When an extension fails

An extension that fails doesn't end your session. octet leaves out what it would
have added, carries on with the other extensions, and names it.

| What happens | What octet does |
|---|---|
| A hook fails, times out or returns something invalid | Skips that hook's change and shows a warning with the extension and hook |
| A hook answers with `deny` | Stops that prompt, tool, compaction or session change |
| A `before_tool_call` hook fails, times out or its process isn't running | Doesn't run that tool; its result names the extension, and the turn goes on |
| A tool fails, times out or its process exits | Gives the model the error as that tool's result; the turn goes on |
| The process crashes | Restarts it. Other extensions and tools that are already running continue |
| It crashes again after eight restarts in a row | Leaves it stopped, shows an error, and starts it again on `/reload` |

A `before_tool_call` hook is a guard: a tool runs only once every guard has
answered. While a guard's extension is stopped, the tools it checks don't run, so
fix it and `/reload`, or disable it in `/extensions`. A mirrored Pi setup in which
no extension handles `tool_call` never blocks a tool.

octet waits a random time before each restart: at most 0.25 seconds at first, and
up to 30 seconds after more crashes. Thirty seconds without a crash resets the
count. A new process never repeats a hook or tool call that the old one had
started.

octet waits this long for an answer:

| Work | Limit |
|---|---|
| `before_prompt` and input hooks, context collection | No limit, as in Pi |
| `provider_context` hooks, which carry Pi's `context` event | 5 seconds for all extensions together |
| Compaction, `/tree` and model turn hooks | 30 seconds each, 2 minutes for all extensions together |
| Tool hooks, session change hooks and other requests | 30 seconds |
| `after_response` hooks | 2 seconds |
| A tool call | 10 minutes |
| A model response from an extension | 30 seconds to start, 15 minutes without output, 60 minutes in total |
| Leaving when octet quits or reloads | 2 seconds, then octet ends the process |

The Pi adapter sets shorter limits for some events; see [slow or stalled
extensions](pi-compatibility.md#slow-or-stalled-extensions).

Prompt hooks have no limit because one may be waiting for your answer. After five
seconds octet names the extension: the status row reads `waiting for <name> · Esc
cancels`, and print, JSON and RPC modes write one line to stderr. Cancelling keeps
your draft and doesn't count as a failure of any extension.

Esc or Ctrl+C cancels the request an extension is working on. If octet itself is
killed, its extensions see their input close and leave.

### Crash log

When an extension process ends unexpectedly, octet adds an entry to
`~/.octet/logs/extension-crashes.log`: the time, extension and version, how long
it ran, the reason, the exit status and its last 20 stderr lines. A deliberate
reload or quit adds nothing.

Only your user can read the file. octet shortens long lines and removes text that
looks like a credential, URL details and JSON bodies, but it can't recognise every
secret an extension prints, so read the file before sharing it. At 256 KiB it moves
to `extension-crashes.log.old`, replacing the previous one.

### Provider-retry observations and advice

The Rust `ProviderRetryKind` and the retained API `0.2` and `0.4` provider-retry
hook wire add `InterruptedInference` / `interrupted_inference` and
`WaitingForNetwork` / `waiting_for_network`. Hooks can veto only the proposed
retry for their operation, or add bounded delay. They can't authorize
unqualified replay, expand budgets, shorten `Retry-After` or override
cancellation. Extension API versions are unchanged.

<details>
<summary>Hook context, operations and events</summary>

`max_attempts` is optional (`Option<usize>` in the Rust hook context, JSON
`null` for sustained pre-send waiting), not a made-up finite denominator.
`ProviderRetryContext.operation: Option<ProviderOperation>` is `None` for main
sampling, serialized as an explicit `"operation": null` (not omitted). Auxiliary
hooks receive `"operation": "local_compaction"`, `"native_compaction"` or
`"terminal_gate"`, including manual native compaction. These hooks can veto only
the proposed retry for that operation, or add delay (cumulative additional delay
capped at five seconds). They don't roll back an unrelated main answer or change
the original failure classification. The existing `before_generation` and
`stream_start` kinds remain. Advice can decline a host-authorized retry or add
bounded delay, but can't authorize unqualified replay, expand budgets, shorten
`Retry-After` or override cancellation. These aren't new API `0.3` request-path
hooks. The session schema version is also unchanged, but the additive
`usage_uncertainty` record evolves its record contract.

`AgentEvent::ProviderWaitingForNetwork` is live recovery telemetry, not
assistant content or run completion. The separate unit
`AgentEvent::ProviderUsageUncertain` reflects durable session accounting
uncertainty: numeric usage and cost values remain known subtotals.
Neither event is assistant output. See the [recovery
boundary](tools.md#recovery-and-security).

</details>

### Cache-warming decision advice (API 0.4)

API `0.4` manifests may declare `hooks = ["cache_warming_decision"]` and
negotiate the matching optional feature. It is offered only to declarations on
API `0.4`, not on frozen `0.1`, retained `0.2`, or canonical `0.3`.

Before every due refresh, `hook/run` supplies a content-free payload:

```json
{"decision":{"phase":"idle","warm_cost_microdollars":100,"miss_cost_microdollars":1000,"continuation_probability":0.15,"expected_savings_microdollars":50,"economics_available":true,"action":"stop"},"model":"cache-model"}
```

`phase` is `streaming` or `idle`; costs and signed expected savings are in
microdollars. The separate execution context carries the host-issued resource
owner, instance and process-generation fence. No prompt, credentials, provider
endpoint, or mutable session is disclosed. Return
`{"cache_warming_decision": "warm"}` or `{"cache_warming_decision": "stop"}`;
an absent or null field is no opinion. Other hook dispositions, prompt contributions and notifications do
not control a refresh.

Hooks run in registration order; the **last returned action wins**. Invalid
responses, remote failures, stale generations and no opinion leave the preceding
host/hook decision unchanged. The process adapter caps each wait at 200 ms; the
host also enforces one aggregate hook budget capped by the original refresh
deadline. Advice cannot enable an off, unsupported or ineligible refresh,
expand any spending/attempt budget, override cancellation, or authorize provider
replay. Keep handlers fast and local: the host alone performs provider I/O.

Native Rust extensions register `CacheWarmingDecisionHook` through
`ExtensionHost::cache_warming_decision_hook`; the read-only
`CacheWarmingDecisionContext` contains the typed `decision`, `model` and durable
`resource_owner`. The Python SDK offers `@ext.cache_warming_decision`, returning
`"warm"`, `"stop"` or `None`, plus typed payload/result models. See the
[SDK recipe](../sdk/python/README.md#cache-warming-decision-advice-api-04) and
[local example](../examples/extensions/cache-warming/README.md). This is bounded
advice, not Pi ABI compatibility or ownership of the cache scheduler.

### Declared API `0.3` session hooks

The optional cleanup hooks are an all-or-nothing pair:

```toml
api_version = "0.3"

[contributes]
hooks = ["session_start", "session_end"]
```

Under canonical API `0.3` the hooks are declared as a pair, and a partial pair
is rejected. Initialization must select both optional `lifecycle_events` and
`hook/run`, or neither. The host sends `session_start` when the product
activates its durable session owner, and `session_end` when that binding
settles.

<details>
<summary>Hook rules, ordering and the separate session service</summary>

These hooks are distinct from the optional `session_lifecycle` service. One
`hook/run` with `hook: "session_start"` is delivered when the coding product
activates its durable session owner, and one with `hook: "session_end"` when
that binding settles.
[`SessionBinding`](extensions/API-0.4-REFERENCE.md#sessionbinding) holds only an
opaque SHA-256-derived owner key, a host-made instance fence and the process
generation. `SessionEnd` adds an outcome, a `shutdown`, `reload`, `crash` or
`cancelled` reason, and a duration in milliseconds. Neither exposes a session
path, a mutable `Session`, a prompt, a host-state snapshot or request-path
context.

Ownership is recorded before start to prevent duplicate pairs. `session_start`
runs off the startup path with the ordinary request deadline, as Pi awaits it;
`session_end` is capped at 250 ms so exit and reload never wait on an extension. Malformed results, timeouts and remote errors become bounded
diagnostics. A valid `deny` or `defer` is recorded but can't veto the host's
lifecycle ownership. Settlement is idempotent and happens before child shutdown.
On an accepted reload, the old generation gets its `interrupted`/`reload` end
before the replacement's start. After a detected crash, the replacement first
gets the old `interrupted`/`crash` end, with the old binding generation, before
its own start. These hooks stay out of the prompt and tool hot path, and they
aren't the legacy `session/started` or `session/settled` observations.

The separate optional `session_lifecycle` capability is offered only when the
interactive product has a safely bound active-session driver. `session/create`
and `session/fork` return durable IDs without switching. `session/switch` takes
an existing workspace session ID, and `session/reload` rereads the active
durable session at an idle boundary. See [the generated request
models](extensions/API-0.4-REFERENCE.md#sessioncreateparams).

</details>

## Retained reference topics

[Retained feature-negotiated hook enrichments](extensions/HOOK-ENRICHMENT.md)
document bounded progress decoration, namespaced pre-persistence metadata and
PostMutation rescans, including current product integration limits.

These anchors keep links from the former combined guide working. The linked
maintenance references keep earlier wire examples and the services API `0.4`
reuses; they are first-party octet material. Version-specific payloads and
host-availability limits still apply.

- <a id="runtime-lifecycle-and-sharing"></a>[Runtime lifecycle and
  sharing](extensions/legacy-authoring.md#runtime-lifecycle-and-sharing)
- <a id="live-tool-catalogs"></a>[Live tool
  catalogs](extensions/legacy-authoring.md#live-tool-catalogs)
- <a id="semantic-presentation-snapshots"></a>[Semantic
  presentation](extensions/legacy-authoring.md#semantic-presentation-snapshots)
- <a id="child-model-session-service"></a>[Child model-session
  service](extensions/legacy-authoring.md#child-model-session-service)
- <a id="optional-kernel-services"></a>[Brokers, correlation, input, and
  approvals](extensions/legacy-authoring.md#optional-kernel-services)
- <a id="python-sdk"></a>[Python SDK status](../sdk/python/README.md) and
  [legacy runtime](../sdk/python/legacy-runtime.md)
- <a id="capability-boundaries"></a>[Capability ownership
  boundaries](extensions/legacy-authoring.md#capability-boundaries)
- <a id="installable-extension-bundles"></a>[Bundle installation, update,
  removal, and
  validation](extensions/legacy-authoring.md#installable-extension-bundles)

See also the [legacy wire reference](extensions/PROTOCOL-REFERENCE.md) and
[project tracking](https://github.com/orgs/skaft-software/projects/5).
