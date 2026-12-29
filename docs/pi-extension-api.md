# Pi extension API ledger

Pi compatibility starts with octet 0.10.0, and we're working toward full
compatibility with existing Pi setups. This ledger records what each part of the
API does in octet today. For installation and launch scope, see
[Pi compatibility](pi-compatibility.md) and the [release notes](releases/v0.10.0.md).

Target: Pi 1.12.0's public extension API,
`packages/coding-agent/src/core/extensions/types.ts` and `docs/extensions.md`.
The rows below were first written against Pi 1.0.2
(`200387122ca450d6387f033949423114a270b96c`); later releases added only
the members listed in [Pi 1.1–1.4](#pi-11-14-additions) and
[Pi 1.5–1.12 additions](#pi-15-112-additions).
Octet replicates that public API under its extension protocol through the
`octet-pi-compat` Node adapter. This ledger describes public API behavior, not
blanket acceptance of third-party packages, private Pi modules, the complete
Pi CLI or the child SDK. Full installed-setup, settings and command parity is a
separate acceptance gate; discovering or loading a package does not pass it.

Status:
**done** (the public behavior passed at least one real Rust-host acceptance
path: real `App`/agent, the real extension process running the adapter with a
Pi fixture, real tools, policy and persistence; only the model provider is
scripted), **implemented** (code and adapter tests exist; no real-host
acceptance yet), **partial** (narrower than Pi), **wrong** (different
semantics), **missing**. Adapter tests against the synthetic host never make
a row done. Statuses are per row, not per member: a row is **partial** when any
listed member or acceptance path is narrower than Pi, even if the rest of that
area is implemented.

Per-example routes, the latest native results, deferrals and merge notes are
in [pi-compat-release-status.md](pi-compat-release-status.md).

| # | Area | Pi members | Status | Code to write |
|---|------|-----------|--------|---------------|
| 1 | Tool call event | `tool_call`: mutate `event.input`, `{block, reason, terminate}` | **done** | Hooks run before admission; the broker authorizes and the tool runs the final arguments. Like Pi, mutated arguments are not re-validated against the schema. `block`, `terminate` and sibling handling pass native `pi_tool_hooks_tests`. |
| 2 | Tool result event | `tool_result`: return `{content, details, structuredContent, isError, usage}` | **done** | Chained per Pi; content without `structuredContent` drops it; policy denials stay denials. Calls blocked by a tool-call hook skip result transformation (native event-parity regression). `usage` is billed and kept out of provider context; image replacement keeps order and is persisted once (native `pi_tool_hooks_tests`). |
| 3 | Custom messages | `sendMessage(msg, {deliverAs, triggerTurn})`, `display`, `details`, `sendUserMessage(text, {deliverAs})`, `before_agent_start` `message` | **partial** | Real-host tests cover text/images, delivery modes, idle wake, persisted customType/details, hidden resume display, before-agent messages, public message_start/end payloads and intact tool pairs, repeated compaction/restart and hook-fault/wire qualification (11 pi_messages_tests). Optional undefined object members in custom-message details follow JSON omission; unsupported values and undefined array slots remain strict. Noninteractive injection remains incomplete. |
| 4 | Session replacement | `ctx.newSession`, `fork`, `switchSession`, `navigateTree`, `reload`, `ctx.shutdown`, `session_before_switch`, `session_before_fork` | **partial** | Real-host newSession setup/parentSession (including requests during a busy turn), saved-file switchSession, writable withSession, delegation-enabled idle new/switch without restarting extensions, before-switch/fork cancellation, and reload or resource rebuild after a pending request pass (13 pi_session_replacement_tests). Command-originated replacement/reload progress and retired-owner fencing also pass native regressions; navigateTree and shutdown remain incomplete. |
| 5 | Tool registration | `registerTool`; fields `name label description parameters execute promptSnippet promptGuidelines renderCall renderResult` | **done** | Native tool registration/execution is covered by pi_tools_surface_tests. Reviewed builtin replacement requires exact owner grants and builtin_tool_overrides_v1, with generation fencing, authoritative effects/replay and restoration after retirement. |
| 6 | Tool definition fields | `outputSchema`, `prepareArguments`, `renderShell`, `annotations`, `defaultActive`, `executionMode`, `exposure`, `namespace`, `constrainedSampling`, `prepareLoadout` | **partial** | Pi field names, outputSchema, prepareArguments, renderShell, defaultActive, constrained sampling and bounded prepareLoadout are mapped. Annotation/namespace observations are preserved. Non-direct exposure and non-sequential execution remain explicit refusals rather than silently weakened semantics. |
| 7 | Tool execution | `execute` result `content` (text and image), `details`, `isError`, `structuredContent`; `onUpdate` with `details`; `ctx.tools`, `ctx.executeTool` | **partial** | Native tests cover text/images, structured output, partial/final details, real ctx.tools and host-admitted ctx.executeTool outcomes. Optional undefined object members in tool details follow JSON omission; unsupported values and arrays remain strict. Complete execution-event/parallel parity remains open. |
| 8 | Runtime registration | `registerTool`, `on` and other registrations after the factory returns | **partial** | Late tools use the native dynamic registry and acknowledged rollback; late observer/render registrations invalidate the appropriate consumer. Other registrations remain constrained by captured capabilities; arbitrary manifest widening is not supported. |
| 9 | Commands | `registerCommand` (`description`, `handler`, `getArgumentCompletions`), `getCommands`, `ctx.waitForIdle`, `ctx.getSystemPromptOptions` | **partial** | Synchronous getCommands reads the native-admitted extension/prompt/available-skill registries through command_catalog_v1, preserving resolved names and imported sourceInfo; real App/adapter catalog tests cover metadata, reload and withdrawal, with a separate revoked-lease regression. This is not original-profile/final-artifact qualification. Argument completions, waitForIdle and bounded getSystemPromptOptions exist. Native `pi_completion_tests` drive the real App, real adapter and real input loops: typing `/cmd ` renders the extension's completions, Up/Down move the menu selection without editing the draft, Tab accepts the fenced choice, a 1.5 s callback neither blocks typing nor replaces a newer draft, and an automatic query never inserts a path. Completion quote/cursor edits outside the native wire profile refuse; complete completion-UI parity remains unqualified. |
| 10 | Shortcuts and flags | `registerShortcut`, `registerFlag`, `getFlag` | **implemented** | Late shortcuts require a successful native registration acknowledgement. Owner-routed peers use bounded controlled invocations with the current counted session parent; older peers retain notification dispatch. Static-name collisions, stale generations and reserved host keys refuse. ASCII Ctrl+Alt letters are supported except the host-reserved Ctrl+Alt+D. Fresh native and original-package qualification remain pending. |
| 11 | Event bus | `pi.events` | **implemented** | — |
| 12 | Session entries | `appendEntry`, `setLabel`, `setSessionName`, `getSessionName`, `ctx.sessionManager` getters | **partial** | The adapter negotiates `session_snapshot_transport_v1`/`session_owner_routes_v1` and receives complete history in bounded chunks, including transfers larger than the legacy mirror. A peer that does not negotiate them keeps the legacy bounded whole-snapshot mirror, which refuses large histories instead of truncating. Additive `session_append_receipts_v1` publishes actual durable grant-less append deltas into the pinned invocation view for immediate getters, with exact revision/head/ancestry/quota checks and no minted grant. Adapter tests cover this receipt contract; fresh native and original-package acceptance remain pending. |
| 13 | Lifecycle events | `agent_start`, `agent_end`, `turn_start`, `turn_end`, `message_start/update/end`, `tool_execution_start/update/end`, `session_start`, `session_shutdown`, `session_info_changed` | **partial** | Bounded message observations and agent_end.messages use committed entry-linked model/usage/stop facts; missing facts are not invented. Actual model-turn hooks, agent_settled, startup/new/resume/fork reasons and shutdown fences are implemented. Native non-resource startup tests qualify startup-before-command and exactly-once headless behavior; failed startup workers block admission. Recoverable observer errors are grouped; veto/cancel/persistence failures remain fail-closed. Negotiated committed_message_events_v1 emits the durable assistant before root tool execution, forwards tool-call deltas and actual execution payloads, and deduplicates later model-turn messages (native scripted event-parity regression). Older peers retain model-turn-end delivery. Reload cutover rebinds authentic native history under the replacement generation's quotas before session_start, without copying invocation authority; unavailable history remains unavailable. Fresh native acceptance of this reload path is pending. Message-end replacement and boundary transformations remain incomplete; original-package/frozen qualification is separate. |
| 14 | Prompt and context events | `input` (`transform`, `handled`), `before_agent_start` (`systemPrompt`, mutable `systemPromptOptions`), `context`, `context_with_system` | **partial** | Native input transform/handled sequencing is qualified; before-agent applied-system and context/context_with_system projections exist. Before-agent handlers share normalized collections, skill/tool snapshots and lazy current-prompt getters; section/scalar replacements are request-local and preserve the native base when unchanged. Opaque replay is provenance-bound; unsupported projections refuse. Full provider-context parity remains incomplete. |
| 15 | Compaction and tree | `ctx.compact`, `session_before_compact`, `session_compact`, `session_compact_failed`, `session_before_tree`, `session_tree` | **implemented** | — |
| 16 | Model and thinking | `setModel`, `setThinkingLevel`, `getThinkingLevel`, `ctx.model`, `ctx.thinkingLevel`, `ctx.scopedModels`, `ctx.modelRegistry`, `model_select`, `thinking_level_select` | **partial** | Native tests cover model facts, scoped views and setModel/setThinkingLevel from an idle command, from startup, and from a hook or retained timer while a turn is active: active requests are never mutated, admission is an explicit queued receipt, a qualified thinking change applies at the next response boundary, and a model change or unqualified thinking applies exactly once at the idle boundary. `getApiKeyAndHeaders` is withheld unless reviewed configuration explicitly opts into `provider_credentials`, and then resolves only the exact requested provider/model; secrets are not sent in status or diagnostics. Missing provider/model facts remain explicit; secret-free OAuth provenance comes from the actual native resolver without credential resolution, with unknown dynamic kinds still refused. Broad provider/auth catalog parity is not established. |
| 17 | Providers | `registerProvider`, `unregisterProvider`, `registerVirtualModel`, `unregisterVirtualModel`, `before_provider_request`, `before_provider_headers`, `after_provider_response`, `provider_stream_event` | **partial** | Explicit custom-provider registration, replacement, selection and streaming pass native tests. `getApiKeyAndHeaders` has a separate explicit reviewed opt-in and exact model scoping. Builtin inheritance and single-object native wrappers use a separate catalog-bound, one-use native continuation; original-package/OAuth parity still requires qualification. Virtual models, provider_stream_event and request-signing credential disclosure remain unsupported; see the adapter README for limits. |
| 18 | Active tools | `getActiveTools`, `getAllTools`, `setActiveTools` | **done** | Real App/adapter startup hooks and commands read authoritative catalogs and acknowledge active-tool selections, including defaultActive and late registration (pi_tools_surface_tests). |
| 19 | Context facts | `cwd`, `hasUI`, `mode`, `signal`, `isIdle`, `hasPendingMessages`, `getSystemPrompt`, `getContextUsage`, `abort`, `isProjectTrusted`, `project_trust`, `pi.getSettings` | **partial** | Mode, settings and available host facts are mapped. End-finalizer contexts report hasUI=false because no foreground UI pump remains; mode/owner and shared frontend facts are unchanged, and unguarded end-hook UI still refuses. isProjectTrusted requires an authoritative native snapshot and applies Pi's no-project-resources rule to its context signal only. It can tighten when resources appear but cannot silently re-promote the same owner when they disappear; native revocation wins and replacement owners reevaluate. This conservative lifecycle differs from Pi's retained setting; native resource admission/trust and tool policy are unchanged. ctx.abort has no root-run abort contract and project_trust events remain unsupported. Missing facts are not invented. |
| 20 | Process execution | `pi.exec` | **partial** | Unix exact-argv execution uses the native effect broker and supervised process groups. Real-host tests cover safe controlled execution, exact approval/refusal, output/status, timeout and AbortSignal cancellation. A command a signal ended reports 128 + the signal number, as in Pi 1.6. Pi 1.5 `maxBuffer`/`truncated` is not supported yet. Windows process-group supervision is missing; results remain bounded by negotiated protocol frame capacity. |
| 21 | MCP | `registerMcpServer`, `unregisterMcpServer`, `getMcpServers`, `mcp_servers_change` | **partial** | Synchronous session registry/change events and transient explicit-direct stdio routing reuse the resident `octet-mcp` manager. Three real Rust App cases pass registration/replacement, actual tool execution/persistence, removal/owner cleanup, headless startup and missing-resident refusal. Connection/capability failures are sanitized background diagnostics and no longer fail session_start or remove the registration. Exposure, HTTP/credentials, expansion, Pi tool namespaces and progress-reset timeout gaps remain explicit in the adapter README. |
| 22 | UI dialogs | `notify`, `confirm`, `input`, `select`, `editor`, `custom` | **partial** | Real Pi UI contract tests pass in the real-host module (14 cases at this candidate), including custom onHandle overlays, `custom` `blocked` (reported as blocked program status, by kind only, until `done()`), dialog keys/countdowns, editor identity, terminal admission, the pre-native input lane and editor calls during prompt hooks. Complete public UI behavior outside these bounded native cases remains unqualified. |
| 23 | UI chrome | `setStatus`, `setWidget`, `setFooter`, `setHeader`, `setTitle`, `setWorkingIndicator`, `setWorkingMessage`, `setWorkingVisible`, `setHiddenThinkingLabel`, `theme`, `getTheme`, `getAllThemes`, `setTheme`, `getToolsExpanded`, `setToolsExpanded`, `onTerminalInput`, `ui_prompt_start/end` | **partial** | Native loader/title/tool-disclosure controls and bounded semantic desktop notification intent pass tests. Disclosure getters observe native Ctrl+O, with immediate reads of pending Pi setters; a host read that takes over 250 ms falls back to the last observation and reports once. `onTerminalInput` now runs a bounded pre-native lane: listeners see the raw terminal spelling in registration order after native reserved actions, the open slash popup and native search-query ownership, but before the slot editor, can consume or replace input, and a slow listener is waited for with input held in order (Pi blocks indefinitely; octet stops waiting only after a 1 s hang limit for the whole chain). A listener that has not answered within that limit is latched off with one diagnostic and that event is delivered unchanged; a throwing listener is reported once and keeps its subscription. `Ctrl+D`, fullscreen-only `Ctrl+G` rescue and input past the existing 256-byte bound bypass the chain; composer Ctrl+G remains consumer/editor input. Real-host acceptance in `pi_ui_contract_tests`; the wire is `terminal_input_intercept_v1`. Imported Pi themes initialize native appearance and Pi helper palettes; explicit native selections win. Native-to-Pi palette synchronization is implemented: the host publishes its active theme snapshot to the retained mount before acknowledging selection. Original-extension theme/coexistence qualification remains separate. |
| 24 | Editor | `setEditorComponent`, `getEditorComponent`, `getEditorText`, `setEditorText`, `pasteToEditor`, `addAutocompleteProvider` | **partial** | Custom editors occupy a single composer slot with native chrome and one native slash popup; native/extension/Pi command names share one registry with collision namespaces. Native idle/busy admission, follow-up, refusal-preserved paste/undo, checkpoint ordering and host-first raw-consumer routing pass real adapter fixtures. Ctrl+G retains editors and rescues only explicit fullscreen views. `Editor` and `CustomEditor` share the native sexy-tui-rs facade, with no inherited JS editing model. All 193 immutable Pi 1.0.2 Editor/history cases plus the separate ownership guard pass against the compiled production service; pure wordWrapLine cases remain library-only evidence. Real App/adapter tests qualify native caret/undo/callbacks and a custom editor's one registry argument menu, suffix-preserving Up/Down/Tab acceptance and late-result rejection after clear/retirement. A mounted custom editor also survives a cancelled sibling `pi.on("input")` hook; input hooks have no host deadline. Draft/history/paste/menu bounds remain deliberate differences from Pi's unbounded engine; arbitrary overrides and complete Editor/UI API parity are not claimed. |
| 25 | Renderers | `renderCall`, `renderResult`, `renderShell`, `registerToolRenderer`, `registerMessageRenderer`, `registerEntryRenderer`, `registerMarkdownTransformer` | **done** | Real App/adapter acceptance covers tool call/result, custom message, private entry and Markdown presentation, including controlled native read execution, persistence, invalidation, resize and active Tern. Bounded driver/source/cache tests cover owner/geometry fences, safe SGR and fallback. Markdown transformers honor Pi 1.6 `messageTypes`; the native transcript requests user, assistant and thinking Markdown. Canonical source and persistence remain unchanged; original-extension corpus qualification is separate. |
| 26 | User bash | `user_bash` (`operations`, `result`) | **partial** | Observed only; results refused. |
| 27 | Helper imports | `@earendil-works/pi-coding-agent`, `pi-ai`, `pi-tui`, `pi-agent-core` and legacy-scope aliases | **partial** | All Pi 1.0.2 public root/compat/core/TUI names are [inventoried and explicitly bound](../extensions/octet-pi-compat/shims/pi-1.0.2/README.md). Pure transcript/text/skill/model helpers and selected local UI components are implemented; individual managed-local helpers still require installed Pi. Static model inventory is not authenticated native availability. Core loops, independent runner construction, raw terminal ownership and unadmitted provider/tool effects remain refused. The host-owned ExtensionRunner participates in the live catalog and dispatch; captured tools and supported builtin factories use native composition and single-use preparation receipts. grep/find/ls execution and Fabric's custom preview-write implementation remain unqualified. Import/capture success does not qualify original-package behavior. The earlier example-load sample remains historical; see [release status](pi-compat-release-status.md). |

## Native session and persistence checkpoints

Session creation and asynchronous setup completion wait for a matching native
prepared-snapshot acknowledgement before releasing lifecycle hooks. Synchronous
setup appends and branch changes return the committed, owner-fenced native inline
facts instead: the Pi factory thread is waiting for that receipt and cannot
process a snapshot preparation until it returns. Each receipt rechecks the live
setup parent, replacement owner, process generation and cancellation; retained
old-session contexts never gain replacement authority. A `withSession` callback
also waits for readable replacement history, not just its session binding;
cancellation or a failed history transfer prevents the callback from running.
V2 delegation uses the same idle replacement path: workers park within a
10-second deadline, then the native root runtime and retained extension
`agent_sessions` services rebind before setup or `withSession`. A timeout keeps
the outgoing session and returns an actionable refusal; outgoing durable child
records remain recoverable when returning to that session.

The integrated source passes these real Rust-host suites (the scripted local
provider replaces inference only). The counts are the test functions in each
module at this candidate:

```sh
cargo test -p octet-coding-agent --lib --locked --offline pi_session_replacement_tests -- --nocapture
# 10 passed: replacement, delegation-enabled new/switch, busy-turn deferral, setup/parentSession, withSession and before-hook cancellation
cargo test -p octet-coding-agent --lib --locked --offline pi_messages_tests -- --nocapture
# 11 passed: text/images, public message events, persistence/resume, delivery, tool pairing, repeated compaction/restart and hook-fault/wire qualification
cargo test -p octet-coding-agent --lib --locked --offline pi_exec_contract_tests -- --nocapture
# 3 passed: exact argv, controlled-policy approval/refusal, timeout and cancellation
```

These qualify the listed interactive and Unix process behaviors, not all
members of rows 3–4 and 20. Those rows remain partial; the outstanding members
above are still required.

<a id="pi-11-14-additions"></a>

## Pi 1.1–1.4 additions

| Pi | Member | octet |
|----|--------|-------|
| 1.1 | `durationMs` on `tool_execution_end` | The host's measured execution time. Tool lifecycle events also carry `toolCallId` and `toolName`. |
| 1.1 | `durationMs`, `outputPad` in the tool render context | Always `undefined` and `0`: octet records no per-result duration for renderers and pads no tool rows. |
| 1.1 | `aborted` on `agent_settled` | `true` when the run was cancelled or interrupted. |
| 1.0.4 | `ToolLoadout.getPromptGuidelines(name)` | Returns the tool's `promptGuidelines`, or `[]`. |
| 1.2 | `reachesTools` on tool definitions | Accepted and returned by `getAllTools()`. octet's native host registers tools at startup, so it doesn't call it; late extension registrations use the dynamic registry. |
| 1.2 | `aliases` on tool namespaces | Accepted (up to 16) and returned by `getAllTools()` and `getNamespace()`. |
| 1.2 | `before_agent_start` `messageType` | Always `"user"`. **Gap:** runs started by `pi.sendMessage(..., { triggerTurn: true })` don't yet fire a `"custom"` event. |
| 1.4 | `@earendil-works/pi-ai/models` import | Resolves like the `pi-ai` root, through the same guarded namespace. |

<a id="pi-15-112-additions"></a>

## Pi 1.5–1.12 additions

No release in this range removed a member or an event.

| Pi | Member | octet |
|----|--------|-------|
| 1.5.1 | `registerMarkdownTransformer(…, { messageTypes })` | Runs on the Markdown surfaces it names. |
| 1.5.1 | `blocked` on `ctx.ui.custom()` | Reports octet as blocked on that kind until `done()`. |
| 1.6.1 | `blockedKind` on `select`, `input` and `confirm` | Reports that kind; by default a question, and a permission for `confirm`. |
| 1.6.1 | `after_provider_response` for errors and retries | Runs for every response, before octet checks its status. |
| 1.8 | `pi.appendUsage()` | **Missing:** the member is absent, so extensions that check for it keep working. |
| 1.8 | `session_before_tree` for a selected message | `entriesToSummarize` includes the selected user or custom message, and `commonAncestorId` is its parent. |
| 1.9 | `outputSchema` in `getAllTools()` | Returned. |
| 1.9 | `label` and `rank` on provider models | Accepted; octet's model list doesn't use them. |
| 1.9 | `samplingParamsByThinkingLevel` on provider models | **Missing:** refused by name, like `samplingParams`. |
| 1.10 | `pi.registerPendingNamespace()`, `pi.getPendingNamespaces()` | Recorded and returned. octet's code mode doesn't wait for such tools; they work once registered. |
| 1.10 | `model` in `systemPromptOptions` | The model of the request, also after a switch. |
| 1.11 | `directCallError` on tool definitions | Accepted; octet doesn't call it. |
| 1.11 | `getDefaultModelId` on providers | Accepted; octet doesn't call it. |

Of the exports added since 1.6, `decodePrintableKey`, `mergeHeaders` and
`SHELL_COMMAND_ENV_VAR` work. The terminal resume helpers, the classifier
registry, `googleInteractionsApi` and `generateChatImagesOpenRouter` fail by name,
because octet owns the terminal and model calls.

The installed-Pi fallback accepts managed Pi 1.0.2 through 1.x. Exports that
first appear after 1.0.2 are refused unless classified; the pure helpers
`formatReadLineRange`, `parseToolCallArguments`, `AI_TELEMETRY_SCHEMA` and
`PI_AI_VERSION` are allowed.

## Existing designs

`docs/design/extension-values-v1.md` slices A–E (typed values, `ResourceRef`,
`OperationDescriptor`, applicable-operation lookup, `BlobRef`) have host
features in source (`resource_refs_v1`, `operation_descriptors_v1`,
`bulk_objects_v1`). The SPICE demonstration (F) is deferred.

## Order

Rows 1–4, then 6–8, then the rest top to bottom.
