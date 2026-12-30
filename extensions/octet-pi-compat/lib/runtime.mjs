import { AsyncLocalStorage } from 'node:async_hooks';
import { SessionTransport, SESSION_FEATURES } from './session-transport.mjs';
import { withContextLimits } from './context-limits.mjs';
import { createJiti, flushResolveCache } from './jiti-resolve-cache.mjs';
import { NativeEsm, nativeEsmAvailable } from './native-esm.mjs';
import { closeSync, constants as fsConstants, fstatSync, lstatSync, openSync, readFileSync, readSync, realpathSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { isDeepStrictEqual } from 'node:util';
import { dirname, extname, isAbsolute, join, relative, resolve, sep } from 'node:path';
import { bounded, facade, fields, invalid, isHostError, namedAPI, ownerKey, plainJSON, rpcError, strict, unsupported, unsupportedAPI } from './errors.mjs';
import { createAPI, createContext, extensionDisplayName, followingEvents, hookEvents, notificationEvents, textOnly } from './api.mjs';
import { commandCompletions, ensureCompletionChain, retireAutocomplete, startCompletionChain } from './completions.mjs';
import { BUILTIN_TOOL_NAMES, toolWire, executeRegisteredTool, prepareRegisteredArguments, createToolContext, toolContent, validateToolContent } from './tools.mjs';
import { discoverResources } from './resources.mjs';
import { cancellable, projectContext } from './provider-context.mjs';
import { customProviderHttp, customProviderHttpChunk, nativeProviderEvent, nativeProviderPayload, checkpointFactoryProviders, validateProviderInitialization, startProviderRegistration, prepareProviderStream, startProviderStream, cancelProviderStream } from './providers.mjs';
import { transformInput } from './context-api.mjs';
import { projectTrustEvent, retainPiProjectTrust } from './project-trust.mjs';
import { Dispatcher, LIVENESS_FEATURE } from './dispatcher.mjs';
import { HookBudget, LoadBudget, UserWait } from './handler-budget.mjs';
import { forgetMcpRegistrations, hasMcpRegistrations, startMcpSession, retireMcpSession } from './mcp.mjs';
import { providerPipeline, pipelineHooks } from './provider-pipeline.mjs';
import { sessionOperation, sessionOperationHooks, sessionReplacement, sessionReplacementHooks } from './session-operations.mjs';
import { modelTurn, modelTurnHooks } from './model-turns.mjs';
import { runMessageMethods, handleRunMessage, rememberPrompt, settleToolResult } from './run-messages.mjs';
import { toolLifecyclePayload } from './tool-events.mjs';
import { registryInferenceEvent } from './model-registry-stream.mjs';
import { compactionCallbackStore, settleCompactions, retireCompactions, cancelCompactions } from './compaction.mjs';
import { beforeAgentStart } from './before-agent-start.mjs';
import { installChildRuntime, retireChildSessions, CHILD_FEATURES, CHILD_METHODS } from './children.mjs';
import { appendReply, entryPayload, leafGrant, replacementStore } from './session-leaf.mjs';
import { RemoteUI } from './remote-ui.mjs';
import { workingLoader, retireWorkingLoader, invalidateWorkingLoader } from './working-loader.mjs';
import { TranscriptRenderers } from './transcript-renderers.mjs';
import { Timers, deadline } from './timers.mjs';
import { activateInstalledPi, classifyLoadFailure, fallbackData, installedPiAliases, piRuntimeMode, scanPiImportGaps } from './installed-pi.mjs';
import { configureLocalPi } from '../shims/local-pi.mjs';
import { emulatedPiAliases, typeboxAliases, UNAVAILABLE_MODULE } from './pi-modules.mjs';
import { discoverPiSetup, resolveThemeFile, SOURCE_EXTENSIONS } from './pi-setup.mjs';
import { readPiTheme } from './theme-palette.mjs';
import { configureAgentDir } from './public-helpers.mjs';
import { ExtensionIssues } from './issues.mjs';
import { installHostKeybindings } from './keybindings.mjs';
import { TerminalInputListeners } from './terminal-input.mjs';
import { bindHostTheme, configureBridgeTheme, nativeTheme } from './theme.mjs';
import { tracePhase } from './startup-trace.mjs';
import { jitiCacheOptions } from './startup-cache.mjs';
import { sharedSourceFingerprints } from './source-fingerprints.mjs';
import { withToolHost } from './tool-host.mjs';
import { createHostedRunner, hostedToolCatalog } from './extension-runner.mjs';

const retainedMethods = new Set([...CHILD_METHODS, 'ui/open', 'ui/close', 'composer/get', 'composer/set', 'composer/insert', 'composer/history', 'shortcut/register', 'session/append_entry', 'session/set_name', 'session/set_label', 'session/send_message', 'session/send_user_message', 'session/compact', 'mcp/replace', 'tools/set_active', 'model/select', 'process/exec', 'provider/credentials', 'pi/settings/update']);
const supportedFeatures = new Set([LIVENESS_FEATURE, ...SESSION_FEATURES, 'session_append_receipts_v1', ...CHILD_FEATURES, 'terminal_input_intercept_v1', 'request_cancellation', 'content_parts', 'request_progress', 'dynamic_tools', 'dynamic_tool_renderers', 'builtin_tool_overrides_v1', 'runtime_commands', 'runtime_command_registration_v1', 'artifacts', 'remote_ui', 'transcript_render_v1', 'lifecycle_events', 'lifecycle_events_v2', 'committed_message_events_v1', 'editor_handoff', 'composer', 'shortcuts', 'session_entries', 'message_injection', 'active_tools', 'autocomplete', 'autocomplete_edit_v1', 'tool_prompt_metadata_v1', 'resource_paths_v1', 'session_control_v1', 'session_compaction_v1', 'pipeline_hooks_v1', 'before_prompt_state_v1', 'input_transform_v1', 'process_exec_v1', 'mcp_registration_v1', 'tool_composition_v1', 'composition_builtin_tools_v1', 'composition_preflight_v1', 'nested_inference_v1', 'provider_proxy_v1', 'provider_request_hooks_v1', 'provider_inheritance_v1', 'provider_google_generative_ai_v1', 'notification_source_v1', 'provider_credentials', 'system_prompt_read', 'run_system_prompt_read_v1', 'command_catalog_v1', 'pi_settings_v1']);
function deferred() { let resolve; const promise = new Promise(r => { resolve = r; }); return { promise, resolve }; }
const cancelled = () => rpcError(-32800, 'request cancelled');

// Measured against every enabled Pi 1.0.2 entrypoint: the largest closure is
// 224 files / 4,268,958 bytes. Leave bounded headroom without package-specific
// exceptions; these are review limits, not a sandbox or computed-import gate.
export const REVIEWED_SOURCE_LIMITS = Object.freeze({
  files: 256,
  bytes: 8 * 1024 * 1024,
  fileBytes: 8 * 1024 * 1024,
});

function missingPath(error) { return error?.code === 'ENOENT' || error?.code === 'ENOTDIR'; }
function sourceFilePath(pathname, baseDirectory) {
  const absolute = resolve(pathname), relativePath = relative(baseDirectory, absolute);
  const parts = relativePath ? relativePath.split(sep) : [];
  let current = baseDirectory;
  for (let index = 0; index < parts.length; index++) {
    const part = parts[index];
    if (!part || part === '.') continue;
    if (part === '..') { current = dirname(current); continue; }
    current = join(current, part);
    let stat;
    try { stat = lstatSync(current, { throwIfNoEntry: false }); }
    catch (error) { if (missingPath(error)) return undefined; throw error; }
    if (!stat) return undefined;
    if (stat.isSymbolicLink()) invalid('reviewed factory source traverses a symlink; configure entrypoints explicitly');
    if (index < parts.length - 1 && !stat.isDirectory()) return undefined;
    if (index === parts.length - 1 && !stat.isFile()) return undefined;
  }
  if (!parts.length) {
    let stat;
    try { stat = lstatSync(absolute); }
    catch (error) { if (missingPath(error)) return undefined; throw error; }
    if (stat.isSymbolicLink()) invalid('reviewed factory source traverses a symlink; configure entrypoints explicitly');
    if (!stat.isFile()) return undefined;
  }
  return realpathSync(current);
}

const IMPORT_SPECIFIERS = /\b(?:from\s*|import\s*\(?\s*|require\s*\(\s*)['"](\.{1,2}\/[^'"\n]+)['"]/g;

// Reads one reviewed source with the TOCTOU guards (O_NOFOLLOW, regular file,
// bounded size, size/mtime/ctime unchanged across the read) and returns its
// digest, byte length and relative-import specifiers. With `fingerprints`, a
// file whose persisted stat fingerprint is unchanged is not read again; the
// fingerprint is taken from the already-open descriptor, so the symlink and
// regular-file checks above still run for every file on every pass.
function readReviewedSource(file, maxBytes, limitMessage, fingerprints) {
  // O_NOFOLLOW is available on the supported Unix platforms. The lstat checks
  // also protect platforms where Node does not expose that flag.
  let fd;
  try { fd = openSync(file, fsConstants.O_RDONLY | (fsConstants.O_NOFOLLOW ?? 0)); }
  catch (error) {
    if (error?.code === 'ELOOP') invalid('reviewed factory source became a symlink; configure entrypoints explicitly');
    throw error;
  }
  try {
    const before = fstatSync(fd, { bigint: true });
    if (!before.isFile()) invalid('reviewed factory source is not a regular file; configure entrypoints explicitly');
    if (before.size > BigInt(maxBytes)) invalid(limitMessage);
    const known = fingerprints?.lookup(file, before);
    if (known) return { hash: known.hash, length: Number(before.size), imports: known.imports };
    // Read at most the size observed plus one byte, so concurrent growth is
    // detected without ever allocating or reading an unbounded source file.
    const size = Number(before.size);
    const buffer = Buffer.allocUnsafe(Math.max(1, Math.min(maxBytes + 1, size + 1)));
    let length = 0;
    while (length < buffer.length) {
      const count = readSync(fd, buffer, length, buffer.length - length, length);
      if (!count) break;
      length += count;
    }
    if (length > maxBytes || length !== size) invalid('reviewed factory source changed during review; configure entrypoints explicitly');
    const after = fstatSync(fd, { bigint: true });
    if (after.size !== before.size || after.mtimeNs !== before.mtimeNs || after.ctimeNs !== before.ctimeNs) {
      invalid('reviewed factory source changed during review; configure entrypoints explicitly');
    }
    const bytes = buffer.subarray(0, length), source = bytes.toString('utf8');
    const hash = createHash('sha256').update(bytes).digest('hex');
    const imports = [...source.matchAll(IMPORT_SPECIFIERS)].map(match => match[1]);
    // Recorded from the pre-read stat, which the post-read stat just confirmed.
    fingerprints?.record(file, before, hash, imports);
    return { hash, length, imports };
  } finally { closeSync(fd); }
}

// Review the bounded relative-import source closure without executing it. Every
// accepted file is hashed; symlink candidates and changed/oversized sources fail closed.
// `options.fingerprints` (a SourceFingerprints) makes unchanged files cheap; it
// never skips the open/fstat checks and a changed fingerprint re-hashes.
export function reviewedSourceHashes(entry, { fingerprints } = {}) {
  const absolute = resolve(entry), initial = sourceFilePath(absolute, dirname(absolute));
  if (!initial) invalid('reviewed factory entrypoint is not a regular file; configure entrypoints explicitly');
  const hashes = {}, queue = [initial];
  let totalBytes = 0, count = 0;
  while (queue.length) {
    const file = queue.shift();
    if (Object.hasOwn(hashes, file)) continue;
    if (count >= REVIEWED_SOURCE_LIMITS.files) {
      invalid(`reviewed factory source closure exceeds ${REVIEWED_SOURCE_LIMITS.files} files; configure entrypoints explicitly`);
    }
    const remaining = REVIEWED_SOURCE_LIMITS.bytes - totalBytes;
    const maxBytes = Math.min(REVIEWED_SOURCE_LIMITS.fileBytes, remaining);
    const limitMessage = remaining < REVIEWED_SOURCE_LIMITS.fileBytes
      ? `reviewed factory source closure exceeds ${REVIEWED_SOURCE_LIMITS.bytes} bytes; configure entrypoints explicitly`
      : `reviewed factory source file exceeds ${REVIEWED_SOURCE_LIMITS.fileBytes} bytes; configure entrypoints explicitly`;
    const { hash, length, imports } = readReviewedSource(file, maxBytes, limitMessage, fingerprints);
    totalBytes += length; count++;
    hashes[file] = hash;
    for (const specifier of imports) {
      const base = resolve(dirname(file), specifier), stem = base.slice(0, base.length - extname(base).length);
      for (const candidate of [base, ...[...SOURCE_EXTENSIONS].map(extension => base + extension), ...[...SOURCE_EXTENSIONS].map(extension => stem + extension), ...[...SOURCE_EXTENSIONS].map(extension => join(base, `index${extension}`))]) {
        const resolved = sourceFilePath(candidate, dirname(file));
        if (resolved) { queue.push(resolved); break; }
      }
    }
  }
  return hashes;
}

class SharedBus {
  constructor(runtime) { this.runtime = runtime; this.listeners = new Map(); }
  facade(factory) {
    const on = (topic, handler, once = false) => {
      this.runtime.assertFactory(factory);
      bounded(topic, 'shared event topic', 256, { controls: true }); if (typeof handler !== 'function') invalid('shared event listener');
      const entries = this.listeners.get(topic) || [];
      if ([...this.listeners.values()].reduce((n, xs) => n + xs.length, 0) >= 1024) throw rpcError(-32012, 'bounds_exceeded shared listeners');
      const captured = this.runtime.scope.getStore();
      const entry = { handler, factory, captured: captured?.state ? captured : null, once };
      entries.push(entry); this.listeners.set(topic, entries);
      const off = () => { const i = entries.indexOf(entry); if (i >= 0) entries.splice(i, 1); };
      entry.off = off; return off;
    };
    return facade({
      on: (topic, handler) => on(topic, handler), once: (topic, handler) => on(topic, handler, true),
      // Pi's bus clears every listener process-wide; this bus is shared by all
      // reviewed factories, so one factory cannot retire another's listeners.
      clear() { unsupported('pi.events.clear', 'the shared bus is retired per owner, never cleared process-wide'); },
      off: (topic, handler) => { for (const entry of [...(this.listeners.get(topic) || [])]) if (entry.handler === handler && entry.factory === factory) entry.off(); },
      emit: (topic, data) => {
        this.runtime.assertFactory(factory);
        const emitter = this.runtime.scope.getStore();
        for (const entry of [...(this.listeners.get(topic) || [])]) {
          if (entry.captured?.state && !entry.captured.state.alive) continue;
          if (entry.once) entry.off();
          const s = { ...(entry.captured || emitter), factory: entry.factory };
          // Pi 1.6.0 core/extensions/loader.ts (pi.events.on reportingHandler) and core/event-bus.ts: a
          // listener's sync throw or rejection never reaches the emitter. It is reported as that
          // extension's `events:<channel>` error, and dropped once the listener's session has ended.
          const report = error => {
            if (entry.captured?.state && !entry.captured.state.alive) return;
            this.runtime.reportCallbackError(`events:${topic}`, entry.factory, error, entry.captured?.state);
          };
          let result;
          try { result = this.runtime.scope.run(s, () => entry.handler(data)); }
          catch (error) { report(error); continue; }
          // Objects/functions never serialize here. Cross-factory object identity
          // and synchronous listener ordering are the actual in-process Pi bus.
          if (result?.then) this.runtime.track(Promise.resolve(result).catch(report), s);
        }
      },
    }, 'pi.events');
  }
  ownerEnded(state) { for (const entries of this.listeners.values()) for (const e of [...entries]) if (e.captured?.state === state) e.off(); }
}

export class Runtime {
  constructor(config, transport) {
    this.config = config; this.transport = transport;
    configureAgentDir(config.pi_agent_dir);
    this.scope = new AsyncLocalStorage(); this.tools = new Map(); this.commands = new Map(); this.shortcuts = new Map(); this.flags = new Map(); this.pendingNamespaces = new Map(); this.events = new Map();
    this.terminalInput = new TerminalInputListeners(this);
    this.bus = new SharedBus(this); this.ui = new RemoteUI(this); this.transcript = new TranscriptRenderers(this); this.timers = new Timers(this);
    this.dispatcher = new Dispatcher(this);
    this.issues = new ExtensionIssues(this); this.initializeEpilogue = Promise.resolve();
    this.states = new Map(); this.active = new Map(); this.features = new Set(); this.flagValues = new Map(); this.failedFactories = new Set(); this.extensionNames = new Map();
    this.nativeSubagentTools = new Set();
    this.loaded = false; this.initialized = false; this.stopping = false; this.hookTail = Promise.resolve(); this.hookQueued = 0;
    this.maxConcurrent = 8; this.foreground = null; this.foregroundWaiters = new Set(); this.autocompleteRegistration = null; this.autocompleteStarted = false; this.autocompleteSettle = null;
    this.entrypoints = [];
    this.runner = createHostedRunner(this);
    this.uninstallChildren = installChildRuntime(this);
    bindHostTheme(this);
  }
  /// Mirror mode is an explicit reviewed opt-in recorded in bridge.json; it is
  /// never inferred from the presence of a Pi agent directory.
  get mirrorPiSetup() { return this.config.mirror_pi_setup === true; }
  get host() { return this.scope.getStore()?.state?.host ?? this.initialHost ?? {}; }
  diagnostic(message) {
    console.error(`[pi-compat] ${String(message).slice(0, 4096)}`);
  }
  entrypoint(factory) { return this.entrypoints[factory] ?? this.config.extensions?.[factory] ?? `<factory ${factory}>`; }
  mouseIntent(enabled) {
    this.require('remote_ui'); const store = this.scope.getStore(); this.assertOwner(store);
    const surface = store.surface;
    if (surface?.closed) {
      if (enabled) unsupported('changing live mouse capture', 'component is closed');
      return; // dispose may repeat the release intent; the host owns restoration.
    }
    if (surface?.phase === 'active' && enabled && !surface.desiredMouseCapture) {
      unsupported('changing live mouse capture', 'declare capture before component activation');
    }
    // Before activation, pending admissions reconcile this latest desired value;
    // they never mutate their frozen request or pretend the host lease changed.
    // A live disable remains teardown intent, not host-authorized reconfiguration.
    if (surface) surface.desiredMouseCapture = enabled;
    (surface?.store ?? store).mouseCapture = enabled;
  }
  require(feature) { if (!this.features.has(feature)) unsupportedAPI(feature, 'feature was not negotiated'); }
  assertSessionOwner(store) {
    if (!store?.state?.owner || !store.state.alive) throw rpcError(-32002, 'not_foreground_owner retained context is unavailable at session binding; retry from the active session');
  }
  assertOwner(store) {
    this.assertSessionOwner(store);
    // Pi retains contexts across turns, not session replacement (pi-reference/
    // node_modules/@earendil-works/pi-coding-agent/dist/core/extensions/runner.js:482-491,613-620).
    // Private background bindings may read their own session, but sharing a
    // process/workspace cannot grant the foreground's terminal/composer authority.
    if (store.state !== this.foreground) throw rpcError(-32002, 'not_foreground_owner context belongs to an inactive session at terminal admission; use the lead session for UI actions');
  }
  assertFactory(factory) {
    if (this.failedFactories.has(factory)) throw rpcError(-32002, 'failed extension factory is unavailable');
  }
  current(factory) {
    this.assertFactory(factory);
    const s = this.scope.getStore();
    // Pi's runner resolves session APIs against its own sessionManager, not a
    // terminal lease (packages/coding-agent/src/core/extensions/runner.ts:884-920).
    // Native workers share this process but retain distinct issued owners.
    this.assertSessionOwner(s); return { ...s, factory };
  }
  hostCall(method, params, store = this.scope.getStore(), requestOptions = {}) {
    store = compactionCallbackStore(this, store);
    if (this.stopping) throw rpcError(-32002, 'host is draining');
    if (!Number.isSafeInteger(store?.id) || store.id < 0) throw rpcError(-32002, 'active numeric parent_request_id required');
    store.controller.signal.throwIfAborted();
    const live = this.active.get(store.id)?.controller === store.controller && store.live;
    const retained = retainedMethods.has(method) && Boolean(store.state?.owner);
    if (!live && !retained) throw rpcError(-32002, `not_foreground_owner ${method} requires a live request`);
    if (retained || retainedMethods.has(method) && method !== 'shortcut/register') {
      this.assertSessionOwner(store);
      if (['ui/open', 'ui/close', 'composer/get', 'composer/set', 'composer/insert', 'composer/history', 'shortcut/register'].includes(method)) this.assertOwner(store);
    }
    const surface = store.surface, checkpoint = method === 'composer/set' && params.editor_checkpoint;
    const independentCheckpoint = retained && surface?.store === store && surface.placement === 'editor'
      && surface.opened && surface.editor && !surface.editor.retired
      && checkpoint?.surface_id === surface.id && checkpoint.mount_id === surface.mountId;
    // Only an actual fenced editor checkpoint or ui/open/ui/close of a
    // detached command outlives normal parent settlement. Detached fullscreen
    // commands return after opening their first surface, but may open a
    // replacement surface (for example after a loading screen) before the
    // response is written. Keep the origin and abort signal so explicit
    // cancellation still retires that UI; omit only the settlement parent.
    // A persistent slot (footer, header, widget, statuses) set from a hook is
    // Pi chrome that outlives the handler: Pi's setFooter is synchronous. Its
    // open/close is likewise never cancelled by the hook's settlement, or a
    // host busy for longer than the presentation join (e.g. a very large
    // session) mounts a surface the adapter has already abandoned and the
    // footer never paints until unrelated input.
    const slotUi = store.surface?.slotKey !== undefined;
    const detachedUi = (store.detached || slotUi) && (method === 'ui/open' || method === 'ui/close');
    const response = this.transport.request(method, {
      parent_request_id: store.id, ...(retained ? { resource_owner: store.state.owner } : {}), ...params,
    }, { parent: live && !detachedUi && !independentCheckpoint ? store.id : undefined,
      signal: requestOptions.signal ?? store.controller.signal,
      ...(requestOptions.onUpdate === undefined ? {} : { onUpdate: requestOptions.onUpdate }),
      timeout: ['confirmation/request', 'input/request'].includes(method) ? null : method === 'process/exec' ? 2147483647 : method === 'provider/infer' ? 60000 : undefined });
    // A host that does not serve this method answers -32601. The method name is
    // this bridge's own vocabulary, so a diagnostic can name it; the rejection
    // itself is unchanged and still reaches the caller first.
    response.catch(error => namedAPI(error, method));
    if (method !== 'session/set_name') return response;
    return response.then(result => {
      // This correlated receipt, not a UI mount or an asynchronous snapshot,
      // commits read-after-write facts. A retired owner cannot accept a late ACK.
      store.controller.signal.throwIfAborted(); this.assertSessionOwner(store);
      fields(result, ['name'], 'session name receipt');
      const name = result.name === null ? null : bounded(result.name, 'committed session name', 4096);
      store.state.host.session_name = name;
      return result;
    });
  }
  appendEntry(type, data, store = this.scope.getStore()) {
    this.require('session_entries');
    if (store?.receiptCursor?.error) throw store.receiptCursor.error;
    // A timed-out context handler may resume while a later handler still owns
    // the hook's leaf. It must not consume that later handler's authority.
    if (store?.providerContext && store.detached) throw rpcError(-32002, 'detached context handler cannot append');
    const clean = entryPayload(type, data);
    // Synchronous host refusals are not ordinary callback exceptions. Retain a
    // redacted fail-closed outcome even if the extension catches the exception.
    const appendFailure = error => {
      if (!store.providerContext) return error;
      const failure = error?.code === -32800 ? error : rpcError(-32002, 'session append failed');
      store.errors.push(failure);
      return failure;
    };
    if (this.stopping) throw rpcError(-32002, 'host is draining');
    this.assertSessionOwner(store); store.controller.signal.throwIfAborted();
    if (!Number.isSafeInteger(store.id) || store.id < 0 || !store.live || this.active.get(store.id)?.controller !== store.controller) throw rpcError(-32002, 'active numeric parent_request_id required for synchronous append');
    const grant = store.leaf?.grant;
    const routed = Boolean(this.sessionTransport && (grant || this.features.has('session_append_receipts_v1')));
    if (store.leaf && !grant) throw appendFailure(rpcError(-32002, 'session_leaf authority exhausted or revoked'));
    if (!grant && !routed && !['command/execute', 'shortcut/execute', 'tool/call'].includes(store.method)) unsupported('synchronous hook append', 'actual host session_leaf grant required');
    // Consume locally before submission, including ambiguous transport failure.
    // Only an authenticated known successor may authorize another append.
    if (store.leaf) store.leaf.grant = null;
    let result;
    try { result = this.transport.requestSync('session/append_entry', {
      parent_request_id: store.id, resource_owner: store.state.owner, entry_type: type, data: clean,
      ...(grant ? { session_leaf: { grant_id: grant.grant_id, activation_epoch: grant.activation_epoch, operation_id: grant.operation_id } } : {}),
    }, { parent: store.id, signal: store.controller.signal, onCancel: () => store.controller.abort(cancelled()) }); }
    catch (error) { throw appendFailure(error); }
    let committed;
    try { committed = appendReply(result, grant, store.state.owner, routed);
      if (routed) this.sessionTransport.append(store, result, grant, committed.successor); }
    catch (error) {
      const ambiguous = rpcError(-32002, `session append outcome unknown: invalid commit reply (${error.message})`);
      // A malformed receipt revokes this invocation, not every factory in
      // the adapter. Never retry a write whose durability is already unknown.
      (store.receiptCursor ??= {}).error = ambiguous;
      if (!store.providerContext) store.errors.push(ambiguous);
      this.reportCallbackError('session/append_entry', store.factory, ambiguous, store.state);
      throw appendFailure(ambiguous);
    }
    if (store.leaf) store.leaf.grant = committed.successor;
    if (routed) return undefined;
    const host = store.state.host;
    const entry = { id: committed.entryId, type: 'custom', customType: type, data: clean, ...(grant ? { parentId: grant.expected_head } : {}) };
    // A durable ACK is the only source of local read-after-write success.
    for (const entries of new Set([host.session_entries, host.session_branch])) if (Array.isArray(entries)) entries.push(entry);
    host.session_leaf_id = committed.head ?? committed.entryId;
    return undefined; // Pi appendEntry is synchronous void, never a Promise.
  }
  track(promise, store = this.scope.getStore()) {
    store = compactionCallbackStore(this, store);
    const p = Promise.resolve(promise);
    // A detached handler (see handler-budget.mjs) no longer belongs to any hook:
    // observe its work so nothing rejects unhandled, but never join it to a flush.
    if (store?.detached) { p.catch(() => {}); return p; }
    // Observe even void setters: failures are returned at a live host boundary or
    // surfaced as bounded background diagnostics, never swallowed.
    p.catch(error => {
      if (store?.live && this.active.has(store.id)) store.errors.push(error);
      else this.backgroundError(error);
    });
    store?.pending?.add(p);
    p.then(() => store?.pending?.delete(p), () => store?.pending?.delete(p));
    return p;
  }
  async flush(store) {
    while (store.pending.size) await Promise.all([...store.pending]);
    if (store.errors.length) throw store.errors[0];
  }
  backgroundError(error) { this.issues.backgroundError(error); }
  reportCallbackError(event, factory, error, state) { this.issues.callback(event, factory, error, state); }
  reportObservationError(event) { this.issues.observation(event); }
  async load() {
    if (this.loaded) return;
    tracePhase('adapter.load.begin');
    let extensions = this.config.extensions;
    if (this.mirrorPiSetup) {
      // Resource discovery is dynamic, but executable sources and static
      // authority stay within the last reviewed capture. Only native host trust
      // admits project factories, never bridge enablement or Pi trust files.
      if (!this.config.registrations || !this.config.entrypoint_sources) invalid('mirror static registrations require review; configure again');
      const setup = discoverPiSetup({ agentDir: this.config.pi_agent_dir, env: process.env, cwd: this.workspace, projectTrusted: this.host.project_trusted === true });
      this.ui.chromeSnapshot.prepare(this.workspace, this.host.project_trusted === true, setup.themesPaths);
      for (const diagnostic of setup.diagnostics.slice(0, 32)) this.diagnostic(`mirror ${diagnostic}`);
      for (const skipped of setup.unsupportedPackages) this.diagnostic(skipped.line);
      this.commandSourceInfos = setup.sourceInfos;
      extensions = setup.extensions.map(entry => realpathSync(entry));
      // Factories the owner explicitly excluded at review stay unloaded; an
      // exclusion only narrows the reviewed grant and is reported each start.
      const excluded = new Map((Array.isArray(this.config.mirror_excluded) ? this.config.mirror_excluded : [])
        .filter(item => typeof item?.entry === 'string').map(item => [item.entry, String(item.reason ?? '')]));
      this.excludedFactories = extensions.filter(entry => excluded.has(entry)).map(entry => ({ entry, reason: excluded.get(entry) }));
      for (const entry of extensions.filter(entry => excluded.has(entry))) this.diagnostic(`mirror excluded at review: ${entry} (${excluded.get(entry).slice(0, 256)}); configure again to retry`);
      extensions = extensions.filter(entry => !excluded.has(entry));
      if (extensions.some(entry => !this.config.extensions?.includes(entry) || !this.config.entrypoint_sources[entry])) invalid('mirror factory list changed; review the Pi setup and configure again');
      this.reviewedFactoriesOmitted = this.config.extensions.some(entry => !extensions.includes(entry));
      const themePath = resolveThemeFile(setup.themesPaths, setup.defaultTheme, setup.diagnostics);
      if (themePath?.endsWith('.json')) configureBridgeTheme({ name: readPiTheme(themePath).name, path: themePath });
      else configureBridgeTheme();
      this.diagnostic(`mirror loading ${extensions.length} enabled Pi ${extensions.length === 1 ? 'extension' : 'extensions'}`);
    }
    if (!Array.isArray(extensions) || extensions.length > 64 || extensions.some(p => typeof p !== 'string')) invalid('bridge extensions must be an explicit list');
    this.entrypoints = [...extensions];
    const advertisedHooks = new Set(this.config.subscribed_hooks ?? []);
    // The module table Pi 1.0.2's own loader uses: Pi packages resolve to the
    // emulated shims, and both TypeBox spellings to the TypeBox Pi ships.
    const aliases = { ...typeboxAliases(), ...emulatedPiAliases() };
    // jiti's content-hashed transform cache, as in Pi 1.0.2, pinned to the
    // adapter's private persistent cache directory.
    const cache = jitiCacheOptions();
    this.jiti = createJiti(import.meta.url, { alias: aliases, moduleCache: true, tryNative: false, ...cache });
    // Reviewed plain-ESM factories load natively with the same alias table
    // (docs/design/pi-native-esm.md); everything else, and any doubt, stays on jiti.
    const nativeSources = this.mirrorPiSetup ? this.config.entrypoint_sources : this.config.native_esm_sources; // the review capture passes its digests here
    const native = nativeSources && typeof nativeSources === 'object' && nativeEsmAvailable() ? new NativeEsm(aliases, UNAVAILABLE_MODULE) : undefined;
    await installHostKeybindings(this);
    // Each extension runs on the route recorded at setup (`extension_runtimes`),
    // or the bridge-wide `pi_runtime`. The installed-Pi route is created only
    // when some extension needs it.
    const globalMode = piRuntimeMode(this.config);
    const routes = this.config.extension_runtimes ?? {};
    if (!routes || typeof routes !== 'object' || Array.isArray(routes)) invalid('extension_runtimes must be a route map');
    if (Object.values(routes).some(mode => mode !== 'shims' && mode !== 'installed')) invalid('extension runtime must be "shims" or "installed"');
    const piAgentDir = this.config.pi_agent_dir;
    if (piAgentDir !== undefined && (typeof piAgentDir !== 'string' || !isAbsolute(piAgentDir))) invalid('pi_agent_dir must be an absolute path');
    if (piAgentDir !== undefined) process.env.PI_CODING_AGENT_DIR = piAgentDir;
    configureLocalPi(piAgentDir);
    let installedJiti;
    const jitiFor = async mode => {
      if (mode !== 'installed') return this.jiti;
      if (!installedJiti) {
        const installed = installedPiAliases(piAgentDir ? { ...process.env, OCTET_PI_AGENT_DIR: piAgentDir } : process.env);
        const candidate = createJiti(import.meta.url, { alias: { ...aliases, ...installed.aliases }, moduleCache: true, tryNative: false, ...cache });
        await activateInstalledPi(candidate, installed.install);
        installedJiti = candidate;
      }
      return installedJiti;
    };
    // One extension that fails to load is reported and skipped; the others
    // still load, as in Pi. A single explicit entrypoint keeps the failure.
    this.loadFailures = [];
    const isolate = extensions.length > 1;
    const setupBudget = new LoadBudget();
    // Earlier factories may change later factories, so path and source checks
    // belong at each ordered import boundary, not in a batch before registration.
    const fingerprints = sharedSourceFingerprints();
    for (const [factory, requestedEntry] of extensions.entries()) {
      let entry = requestedEntry, mode = routes[entry] ?? globalMode, preparationError, verificationFailure, factoryFailed = false;
      try {
        entry = realpathSync(entry);
        mode = routes[entry] ?? globalMode;
      } catch (error) { preparationError = error; }
      const verifySources = () => {
        try {
          // Cold combined capture carries the same reviewed closure as a live mirror.
          const reviewed = nativeSources?.[entry];
          if ((this.mirrorPiSetup || reviewed) && !isDeepStrictEqual(reviewed, reviewedSourceHashes(entry, { fingerprints }))) invalid(`reviewed factory sources changed: ${entry}; review and configure again`);
          if (this.config.entrypoint_sha256?.[entry]) {
            const actual = createHash('sha256').update(readFileSync(entry)).digest('hex');
            if (actual !== this.config.entrypoint_sha256[entry]) invalid(`reviewed factory changed: ${entry}; configure again`);
          }
        } catch (error) { verificationFailure = error; throw error; }
      };
      const previousTools = new Map(this.tools);
      const restoreProviders = checkpointFactoryProviders(this);
      try {
        // Preserve U28's per-extension notification attribution.
        this.extensionNames.set(factory, extensionDisplayName(entry));
        if (preparationError && this.mirrorPiSetup) throw preparationError;
        // A changed reviewed source must refuse before importing installed Pi.
        if ((this.mirrorPiSetup || nativeSources?.[entry]) && mode === 'installed' && !installedJiti) verifySources();
        const jiti = mode === 'installed' ? await jitiFor(mode) : this.jiti;
        try {
          if (preparationError) throw preparationError;
          const fn = await setupBudget.settle(async () => {
            verifySources();
            // A native probe evaluates the module once; jiti then returns that same
            // instance through its usual default/interop wrapper. A declined probe
            // may have executed code before failing, so recheck before fallback.
            if (native && mode !== 'installed') await native.attempt(entry, nativeSources[entry], verifySources);
            return jiti.import(entry, { default: true });
          });
          tracePhase(`adapter.factory.import.${factory}`);
          if (typeof fn !== 'function') invalid(`default export must be a factory: ${entry}`);
          const s = { id: this.initializingId, controller: new AbortController(), factory, pending: new Set(), errors: [], live: false };
          const api = this.mirrorPiSetup ? { ...createAPI(this, factory) } : createAPI(this, factory);
          // A setup that was cut off (below) keeps running; whatever it adds
          // after that point is refused, not registered behind the host's back.
          for (const method of ['registerTool', 'registerProvider', 'registerCommand', 'registerShortcut', 'registerFlag', 'on']) {
            const add = api[method];
            if (typeof add === 'function') api[method] = (...args) => { this.assertFactory(factory); return add(...args); };
          }
          // Tools use the negotiated, native-acknowledged dynamic catalog path;
          // the other mirror static surfaces cannot grow via retained APIs.
          // Resource callbacks remain dynamic and host-admitted.
          if (this.mirrorPiSetup) for (const method of ['registerCommand', 'registerShortcut', 'registerFlag', 'registerMessageRenderer', 'registerEntryRenderer']) {
            const register = api[method];
            api[method] = (...args) => {
              if (this.loaded) invalid(`mirror ${method} changed static registrations; review and configure again`);
              return register(...args);
            };
          }
          const factoryCallback = await this.dispatcher.begin(s, 'factory', entry, setupBudget.wait());
          const setup = Promise.resolve().then(() => this.scope.run(s, () => fn(api)))
            .finally(() => this.dispatcher.finish(factoryCallback));
          try { await setupBudget.settle(() => setup); }
          catch (error) {
            factoryFailed = true;
            if (error?.name === 'FactoryStalled') { await this.dispatcher.interrupt(factoryCallback); s.controller.abort(error); }
            throw error;
          }
          tracePhase(`adapter.factory.registered.${factory}`);
          // Mirror mode advertises one fixed hook set recorded at configure time.
          // A hook outside it would be silently inert at the host, so name it and
          // skip the factory instead of claiming a partial mirror.
          if (this.mirrorPiSetup) {
            const registered = new Set();
            for (const [event, list] of this.events) {
              if (list.some(entry => entry.factory === factory) && hookEvents[event]) registered.add(hookEvents[event]);
            }
            const unsupportedHooks = [...registered].filter(hook => !advertisedHooks.has(hook)).sort();
            if (unsupportedHooks.length) {
              throw rpcError(-32601, `unsupported_feature mirror hook ${unsupportedHooks.join(', ')}: not advertised by this mirror configuration; re-run configure.mjs --mirror after reviewing the Pi setup`);
            }
          }
        } catch (error) { throw error === verificationFailure || mode === 'installed' || error?.name === 'FactoryStalled' ? error : await classifyLoadFailure(error, entry, this.jiti); }
      } catch (error) {
        this.forgetFactory(factory, entry);
        // Capture stays strict for a lone entrypoint so configure can exclude
        // it. Live factory exceptions are contained even for a lone factory;
        // source verification and native authority refusals remain authoritative.
        // Pi loader.ts:618-658 returns a failed load without activating it.
        const liveFactoryFailure = this.initializingId !== undefined && error !== verificationFailure && !isHostError(error);
        if (!isolate && !liveFactoryFailure && !(this.mirrorPiSetup && error?.name === 'FactoryStalled')) throw error;
        this.tools = previousTools;
        restoreProviders();
        const failure = { entry, route: mode, error: String(error?.message || error).slice(0, 1024), code: error?.code, name: error?.name, ...(liveFactoryFailure && factoryFailed ? { stage: 'factory' } : {}) };
        this.loadFailures.push(failure);
        // configure consumes this exact review-only diagnostic; capture has no
        // prompt or session. Live startup uses the safe grouped issue block.
        if (this.initializingId === undefined) console.error(`[pi-compat] skipped ${entry}: ${failure.error}`);
      }
    }
    fingerprints.flush();
    this.loaded = true;
    flushResolveCache(); // persist newly learned module resolutions once per launch
    tracePhase('adapter.load.ready', `factories=${extensions.length} failures=${this.loadFailures.length}`);
    if (this.tools.size > 256 || this.commands.size > 256 || this.flags.size > 64 || this.shortcuts.size > 64) throw rpcError(-32012, 'bounds_exceeded registrations');
  }
  // Removes everything a factory registered before its load failed.
  forgetFactory(factory, entry) {
    this.failedFactories.add(factory);
    for (const map of [this.tools, this.commands, this.shortcuts, this.flags]) {
      for (const [key, value] of [...map]) if (value.factory === factory) map.delete(key);
    }
    for (const [event, list] of [...this.events]) {
      const kept = list.filter(value => value.factory !== factory);
      if (kept.length) this.events.set(event, kept); else this.events.delete(event);
    }
    for (const entries of this.bus.listeners.values()) for (const value of [...entries]) if (value.factory === factory) value.off();
    this.transcript.factories.delete(factory);
    this.timers.clearWhere(store => store?.factory === factory);
    forgetMcpRegistrations(this, entry);
  }
  toolExecution(name) {
    const entry = hostedToolCatalog(this.runner).get(name);
    if (!entry) invalid(`unknown hosted tool ${name}`);
    return entry.definition;
  }
  metadata() {
    const tools = hostedToolCatalog(this.runner);
    const hooks = [...new Set(this.config.subscribed_hooks ?? [...this.events.keys()].filter(e => hookEvents[e]).map(e => hookEvents[e]))];
    // Message history needs the real prompt and durable assistant/tool commits,
    // even when the factory subscribes only to Pi notification events. These
    // native inputs do not create public Pi callbacks or bypass feature checks.
    if (['agent_end', 'message_start', 'message_update', 'message_end'].some(event => this.events.has(event))) for (const name of ['before_prompt', 'model_turn_end']) if (!hooks.includes(name)) hooks.push(name);
    const notifications = [...Object.values(notificationEvents), ...Object.values(followingEvents)].some(event => this.events.has(event));
    // Commands and notification-only factories need real owner lifecycle
    // bindings even when they have no Pi session_start/session_end callbacks.
    if (this.commands.size || this.shortcuts.size || this.transcript.factories.size || [...this.tools.values()].some(tool => tool.definition.renderCall || tool.definition.renderResult) || hasMcpRegistrations(this) || this.events.has('mcp_servers_change') || this.events.has('project_trust') || notifications || hooks.length) for (const name of ['session_start', 'session_end']) if (!hooks.includes(name)) hooks.push(name);
    const completions = [...this.commands].filter(([, command]) => command.definition.getArgumentCompletions).map(([name]) => name);
    return {
      ...(completions.length ? { argument_completions: completions } : {}),
      ...(this.transcript.factories.size ? { transcript_renderers: this.transcript.metadata() } : {}),
      tools: [...tools].map(([name, tool]) => toolWire(name, tool)),
      commands: [...this.commands].map(([name, { definition: d }]) => ({ name, description: d.description?.trim() ? d.description : name })),
      hooks: hooks.sort(), flags: [...this.flags].map(([name, { definition }]) => ({ name, ...definition })),
      shortcuts: [...this.shortcuts].map(([key, { definition: d, nativeName }], i) => ({ name: nativeName ?? this.config.registrations?.shortcuts?.find(shortcut => shortcut.key === key)?.name ?? `pi-shortcut-${i}`, key, description: d.description || key })),
      events: [...this.events.keys()].sort(),
      tool_renderers: [...this.tools].filter(([, t]) => t.definition.renderCall || t.definition.renderResult).map(([name]) => name),
    };
  }
  async initialize(params, store) {
    if (this.initialized) invalid('already initialized');
    if (params.api_version !== '0.4' || params.protocol?.version !== '0.4') throw rpcError(-32010, 'requires feature-negotiated API 0.4');
    const required = params.protocol.required_features || [];
    if (required.some(f => !supportedFeatures.has(f))) unsupported('initialize required feature');
    this.features = new Set([...required, ...(params.protocol.optional_features || [])].filter(f => supportedFeatures.has(f)));
    for (const f of ['request_cancellation', 'content_parts']) this.require(f);
    if (this.features.has('session_compaction_v1')) this.require('session_control_v1');
    if (this.features.has('run_system_prompt_read_v1')) this.require('system_prompt_read');
    if (this.features.has('runtime_command_registration_v1')) this.require('runtime_commands');
    if (this.features.has('transcript_render_v1') || this.features.has('terminal_input_intercept_v1')) this.require('remote_ui');
    const builtinOverrides = params.capabilities?.builtin_tool_overrides === undefined ? [] : params.capabilities.builtin_tool_overrides;
    if (!Array.isArray(builtinOverrides) || builtinOverrides.length > BUILTIN_TOOL_NAMES.length
        || new Set(builtinOverrides).size !== builtinOverrides.length
        || builtinOverrides.some(name => !BUILTIN_TOOL_NAMES.includes(name))) invalid('builtin tool override grant');
    this.builtinToolOverrides = new Set(builtinOverrides);
    if (builtinOverrides.length) this.require('builtin_tool_overrides_v1');
    else {
      if (required.includes('builtin_tool_overrides_v1')) invalid('builtin tool override feature requires a native grant');
      this.features.delete('builtin_tool_overrides_v1');
    }
    this.maxConcurrent = Math.min(8, params.protocol.limits?.max_concurrent_requests || 1);
    const routed = SESSION_FEATURES.filter(f => this.features.has(f));
    if (routed.length && (routed.length !== 2 || this.maxConcurrent < 2 || !this.features.has('session_entries'))) invalid('paired session transport requirements');
    if (this.features.has('session_append_receipts_v1') && routed.length !== 2) invalid('session append receipts require paired session transport');
    if (routed.length) {
      const frame = params.protocol.limits?.max_message_bytes;
      this.sessionTransport = new SessionTransport(this, params.protocol.session_snapshot_transport_v1, frame);
      this.transport.setFrameLimit(frame);
    } else if (params.protocol.session_snapshot_transport_v1 !== undefined) invalid('session transport without paired features');
    this.namespace = params.extension?.name;
    this.scratchDirectory = params.artifact_directory;
    this.initialHost = params.host || {}; this.workspace = params.workspace; this.initializingId = store.id;
    // Product-owned configuration, not an extension API grant. Rust separately
    // withholds these names from both initial and dynamic catalogs. Pi's runner
    // (packages/coding-agent/src/core/extensions/runner.ts:636-647) keeps the
    // first extension registration; native delegation must retain its own fleet.
    const nativeSubagentTools = JSON.parse(process.env.OCTET_PI_NATIVE_SUBAGENT_TOOLS ?? '[]');
    if (!Array.isArray(nativeSubagentTools) || nativeSubagentTools.length > 256
      || nativeSubagentTools.some(name => typeof name !== 'string' || !/^subagent_[A-Za-z0-9_]{1,119}$/.test(name))) invalid('native subagent tool ownership');
    this.nativeSubagentTools = new Set(nativeSubagentTools);
    for (const flag of params.flag_values || []) this.flagValues.set(flag.name, flag.value);
    await this.load();
    validateProviderInitialization(this);
    const metadata = this.metadata(), declared = params.contributes || {};
    this.admittedHooks = new Set(declared.hooks || []);
    if (metadata.argument_completions?.length) this.require('autocomplete');
    // A provider-only preflight has no resource consumer. It omits the
    // mirror's synthesized hook, not any extension's reviewed hook. Keep
    // comparing the full capture below; trim only the admitted wire surface.
    const hooks = this.mirrorPiSetup && !this.features.has('resource_paths_v1') && !this.admittedHooks.has('resources_discover')
      ? metadata.hooks.filter(hook => hook !== 'resources_discover') : metadata.hooks;
    if (hooks.includes('resources_discover')) this.require('resource_paths_v1');
    if (metadata.hooks.some(hook => hook === 'provider_context' || sessionOperationHooks.includes(hook) || modelTurnHooks.includes(hook))) this.require('session_entries');
    if (metadata.hooks.some(hook => pipelineHooks.includes(hook))) this.require('pipeline_hooks_v1');
    if (metadata.events.includes('before_agent_start')) this.require('before_prompt_state_v1');
    if (metadata.events.includes('input')) this.require('input_transform_v1');
    if (metadata.tools.some(tool => tool.prompt_snippet !== undefined || tool.prompt_guidelines !== undefined)) this.require('tool_prompt_metadata_v1');
    // Only uncaptured manual entrypoints use a wholly dynamic renderer catalog.
    // Reviewed snapshots and mirrors retain their captured static registrations.
    if (!this.config.registrations && metadata.tool_renderers.length) this.require('dynamic_tool_renderers');
    // A skipped extension leaves its declared registrations unused; nothing
    // beyond the reviewed declarations may appear.
    const skipped = this.loadFailures?.length > 0 || this.reviewedFactoriesOmitted === true;
    if (skipped && !isDeepStrictEqual([...metadata.commands.map(command => command.name)].sort(), [...(declared.commands || [])].sort())) this.require('runtime_commands');
    for (const [kind, names] of [['tools', metadata.tools.map(t => t.name)], ['commands', metadata.commands.map(c => c.name)], ['hooks', hooks], ['tool_renderers', metadata.tool_renderers]]) {
      if (kind === 'tools' && this.features.has('dynamic_tools')) continue;
      if (kind === 'commands' && this.features.has('runtime_commands')) continue;
      if (kind === 'tool_renderers' && this.features.has('dynamic_tool_renderers')) continue;
      const allowed = [...(declared[kind] || [])];
      const matches = skipped ? names.every(name => allowed.includes(name)) : JSON.stringify(allowed.sort()) === JSON.stringify([...names].sort());
      if (!matches) invalid(`manifest ${kind} differs from reviewed registrations: ${names.join(', ')}`);
    }
    const staticMetadata = this.config.registrations;
    if (staticMetadata) {
      const staticSurface = value => {
        if (this.mirrorPiSetup) return value;
        const { tools, ...rest } = value; return rest;
      };
      const matches = skipped
        ? Object.entries(staticSurface(metadata)).every(([kind, values]) => values.every(value => (staticMetadata[kind] || []).some(allowed => isDeepStrictEqual(value, allowed))))
        : isDeepStrictEqual(staticSurface(staticMetadata), staticSurface(metadata));
      if (!matches) invalid('reviewed registration metadata changed; configure again');
    }
    for (const [name, { definition: d }] of this.flags) {
      const value = this.flagValues.get(name) ?? d.default;
      if (d.type === 'integer' ? !Number.isSafeInteger(value) : typeof value !== d.type) invalid(`flag ${name} type`);
    }
    if (metadata.shortcuts.length) this.require('shortcuts');
    // Static reviewed shortcut declarations are admitted during native startup.
    // A reverse registration here would wait for a frontend that is not live yet.
    if (skipped ? !metadata.shortcuts.every(shortcut => (declared.shortcuts || []).some(allowed => isDeepStrictEqual(shortcut, allowed))) : !isDeepStrictEqual(declared.shortcuts || [], metadata.shortcuts)) invalid('manifest shortcuts differ from reviewed registrations');
    // Validate the full reviewed surface before dropping local handlers. Return
    // that surface for native negotiation; Rust filters the authoritative wire
    // catalog. Getters/renderers must not attribute native tools to Pi handlers.
    const withheld = new Map();
    for (const [name, entry] of this.tools) if (this.nativeSubagentTools.has(name)) {
      const names = withheld.get(entry.factory) ?? []; names.push(name); withheld.set(entry.factory, names);
      this.tools.delete(name);
    }
    for (const [factory, names] of withheld) this.issues.withheldTools(factory, names);
    this.initialized = true;
    return {
      // Shortcuts are static on the host wire. Keep the reviewed declarations;
      // invoking one from a skipped factory refuses instead of running stale JS.
      api_version: '0.4', tools: metadata.tools, commands: metadata.commands, shortcuts: skipped ? (declared.shortcuts || []) : metadata.shortcuts,
      protocol: { version: '0.4', features: [...this.features], limits: { max_concurrent_requests: this.maxConcurrent, ...(this.sessionTransport ? { max_message_bytes: this.sessionTransport.frame } : {}) },
        ...(this.sessionTransport ? { session_snapshot_transport_v1: this.sessionTransport.profile } : {}),
        ...(this.features.has('lifecycle_events') ? { lifecycle_events: ['turn/started', 'turn/settled', 'tool/started', 'tool/settled'] } : {}) },
    };
  }
  // One Pi-style block after initialize, not a separate notice per issue kind.
  reportStartupIssues() { this.issues.startup(); }
  // Late renderer registrations are still inert without the native consumer.
  reportInertRenderers() { this.issues.reportInertRenderers(); }
  /// The completion chain lives in one place: `lib/completions.mjs`. These
  /// wrappers only expose it to the initialize path and to provider admission.
  ensureAutocompleteChain() {
    return ensureCompletionChain(this);
  }
  /// Called before the initialize reply is written, so no completion query can
  /// see a missing chain while that reply is in flight.
  armAutocomplete() {
    if (this.autocompleteStarted || !this.features.has('autocomplete') || !this.commands.size) return this.autocompleteRegistration;
    return ensureCompletionChain(this);
  }
  registerAutocomplete(contribution = false) {
    return startCompletionChain(this, contribution);
  }
  bind(params, store, { foreground = store.method === 'hook/run' && params.hook === 'session_start', requireLeaf, preparationHead, historyPreparation = false } = {}) {
    const context = params.context || {};
    let promptReadScope;
    if (context.system_prompt_scope !== undefined) {
      this.require('run_system_prompt_read_v1');
      promptReadScope = bounded(context.system_prompt_scope, 'run system prompt scope', 256);
    }
    if (Object.hasOwn(context.host || {}, 'theme')) nativeTheme(context.host.theme);
    const owner = context.resource_owner || params.payload?.binding;
    if (!owner) {
      if (params.session_leaf !== undefined || requireLeaf) invalid('complete resource_owner required');
      return;
    }
    const key = ownerKey(owner);
    for (const field of ['session_id', 'extension_instance_id']) bounded(owner[field], `resource_owner ${field}`, 256);
    if (context.resource_owner && params.payload?.binding && ownerKey(params.payload.binding) !== key) invalid('session lifecycle binding owner');
    const lifecycle = store.method === 'hook/run' && ['session_start', 'session_end'].includes(params.hook);
    // Validate private authority before touching any retained state. A hook's
    // session binding is not a host foreground lifecycle transition.
    let grant;
    if (params.session_leaf !== undefined) {
      if (!['hook/run', 'tool/call'].includes(store.method)) invalid('session_leaf requires hook/run or tool/call');
      grant = leafGrant(params.session_leaf, owner);
      if (Object.hasOwn(context.host || {}, 'session_leaf_id') && context.host.session_leaf_id !== grant.expected_head) invalid('session_leaf snapshot head');
    }
    if (requireLeaf && (!grant || preparationHead !== undefined && grant.expected_head !== preparationHead)) unsupported(requireLeaf, requireLeaf === 'provider_context' ? 'matching native session_leaf preparation required' : 'actual native session_leaf consumer required');
    let state = this.states.get(key);
    // Revisiting a session creates a new incarnation. Captured old contexts
    // still point at their retired state and must never become live again.
    const inertRevisit = historyPreparation && store.method === 'session/snapshot/prepare' && state && !state.alive;
    if (state && !state.alive && !inertRevisit && !(store.method === 'hook/run' && params.hook === 'session_start')) {
      throw rpcError(-32002, 'not_foreground_owner settled owner');
    }
    if (!lifecycle && this.foreground && (owner.extension_instance_id !== this.foreground.owner.extension_instance_id || owner.process_generation !== this.foreground.owner.process_generation)) throw rpcError(-32002, 'not_foreground_owner process binding');
    // Commands/shortcuts are foreground actions, not a way to switch a live
    // foreground owner. Their first binding supports hosts without start hooks.
    foreground ||= !this.foreground && ['command/execute', 'shortcut/execute'].includes(store.method);
    if (!foreground && this.foreground && state !== this.foreground && ['command/execute', 'shortcut/execute'].includes(store.method)) throw rpcError(-32002, 'not_foreground_owner command belongs to an inactive session');
    if (!state || !state.alive) {
      state = { key, owner: Object.freeze({ ...owner }), alive: true, workspace: context.workspace || this.workspace, host: { ...this.initialHost, ...(context.host || {}) }, statuses: new Map(), branchListeners: new Set(), uiQueues: new Map(), parent: store.id };
      // Pi agent-session-runtime.ts:199-223 permits switching back to a file.
      // Its native history must be prepared before session_start, but preparing
      // bytes cannot revive old contexts or acquire foreground action authority.
      if (!inertRevisit) this.states.set(key, state);
    } else {
      state.workspace = context.workspace || state.workspace;
      state.host = { ...state.host, ...(context.host || {}) }; state.parent = store.id;
    }
    retainPiProjectTrust(state);
    this.actionsInitialized = true;
    store.state = state;
    if (promptReadScope !== undefined) store.promptReadScope = promptReadScope;
    if (grant) store.leaf = store.activation?.leaf ?? { grant };
    if (foreground) {
      if (this.foreground && this.foreground !== state) this.retire(this.foreground).catch(e => this.backgroundError(e));
      this.foreground = state;
      for (const waiter of this.foregroundWaiters) waiter(state);
    }
  }
  prepareSessionReplacement(store) {
    // Admission belongs before session/create: its native lifecycle retires the
    // old session before returning the setup receipt. Only this live command's
    // one-shot continuation survives; no retained context gains new authority.
    this.assertOwner(store);
    const previous = store.state;
    const liveCommand = () => {
      store.controller.signal.throwIfAborted();
      if (this.stopping || store.method !== 'command/execute' || !store.live || this.active.get(store.id)?.controller !== store.controller) throw rpcError(-32002, 'not_foreground_owner replacement requires its live command');
    };
    liveCommand();
    let consumed = false;
    return (context, sessionId) => {
      liveCommand();
      if (consumed || store.state !== previous || this.foreground !== previous) throw rpcError(-32002, 'not_foreground_owner replacement continuation retired');
      consumed = true;
      const next = context?.resource_owner;
      ownerKey(next);
      if (next.extension_instance_id !== previous.owner.extension_instance_id || next.process_generation !== previous.owner.process_generation || next.session_id === previous.owner.session_id) invalid('replacement receipt owner');
      if (context.host?.session_id !== sessionId) invalid('setup replacement session id');
      const fresh = replacementStore(store);
      this.bind({ context }, fresh, { foreground: true });
      return fresh;
    };
  }
  // Session facts for one bound store. The negotiated history transport only
  // overlays the fields it delivers (entries, branch, leaf, file, header,
  // labels); it never changes the owner or who is foreground.
  sessionFacts(store) {
    return this.sessionTransport ? this.sessionTransport.host(store) : store.state.host;
  }
  // Resolves once the host binds the session that replaced the active one.
  foregroundFor(sessionId, signal) {
    signal.throwIfAborted();
    if (this.foreground?.alive && this.foreground.host.session_id === sessionId) return Promise.resolve(this.foreground);
    return new Promise((resolve, reject) => {
      const cleanup = () => { this.foregroundWaiters.delete(waiter); signal.removeEventListener('abort', abort); };
      const waiter = state => { if (state.alive && state.host.session_id === sessionId) { cleanup(); resolve(state); } };
      const abort = () => { cleanup(); reject(signal.reason); };
      this.foregroundWaiters.add(waiter);
      signal.addEventListener('abort', abort, { once: true });
    });
  }
  async retire(state) {
    retireWorkingLoader(state);
    cancelProviderStream(this, undefined, state);
    this.transcript.retire(state);
    this.sessionTransport?.retire(state);
    state.alive = false; state.contextFailureNotices?.clear(); this.terminalInput.retire(state); retireMcpSession(state); retireAutocomplete(state); retireCompactions(this, state); retireChildSessions(this, state); this.timers.owner(state); this.bus.ownerEnded(state); state.branchListeners.clear();
    // Session-scoped hooks are cancelled on their own owner retirement, never
    // another hook's private binding. Replacement commands retain their parent.
    for (const store of this.active.values()) if (store.state === state && (store.resourceDiscovery || store.providerContext || store.method === 'hook/run' && !['session_start', 'session_end'].includes(store.hook))) store.controller.abort(cancelled());
    await this.ui.ownerEnded(state);
  }
  updated(params) {
    const key = ownerKey(params.resource_owner);
    // A routed publication always invalidates its own delivery barrier first;
    // that is delivery bookkeeping for any owner, never a foreground change.
    const routedPublication = this.sessionTransport && params.host?.session_view_revision !== undefined;
    if (routedPublication) {
      const revision = params.host.session_view_revision;
      if (!Number.isSafeInteger(revision) || revision < 1) invalid('session view revision');
      this.sessionTransport.invalidate(params.resource_owner, revision);
    }
    const state = this.states.get(key);
    if (this.sessionTransport && params.host && Object.keys(params.host).length === 1 && typeof params.host.has_pending_messages === 'boolean') {
      if (!state?.alive) return;
      state.host = { ...state.host, has_pending_messages: params.host.has_pending_messages };
      return;
    }
    if (routedPublication) {
      // Retained host facts belong to the current foreground only. For any
      // other owner the invalidation above is the whole effect: that is a
      // delivery fact, not a refusal.
      if (!this.features.has('remote_ui') || !state?.alive || state !== this.foreground) return;
    } else {
      this.require('remote_ui');
      if (!state || !state.alive || state !== this.foreground) throw rpcError(-32002, 'not_foreground_owner context/updated');
    }
    const next = plainJSON(params.host, 'host snapshot', 524288);
    if (Object.hasOwn(next, 'theme')) nativeTheme(next.theme);
    const previous = state.host.git_branch; state.host = { ...state.host, ...next };
    retainPiProjectTrust(state);
    if (Object.hasOwn(next, 'theme')) invalidateWorkingLoader(state);
    if (previous !== state.host.git_branch) for (const listener of state.branchListeners) listener();
    for (const surface of this.ui.surfaces.values()) if (surface.store.state === state) this.scope.run(surface.store, () => { surface.tui.invalidate(); surface.requestRender(); });
  }

  async runEvent(event, value, store, { veto = false } = {}) {
    const budget = new HookBudget(this, store, event);
    try {
      for (const entry of [...this.events.get(event) || []]) {
        store.controller.signal.throwIfAborted();
        const childStore = { ...store, factory: entry.factory };
        let result;
        try {
          const run = await budget.run(entry, childStore, () => this.scope.run(childStore, () => entry.handler(value, createContext(this, childStore))), {
            consume: result => this.scope.run(childStore, () => {
              if (result === undefined) return;
              if (veto && result && typeof result === 'object' && Object.keys(result).every(k => ['block', 'reason', 'terminate'].includes(k))) {
                // Pi packages/coding-agent/src/core/extensions/runner.ts:1255-1259
                // consumes block after awaiting the handler. Keep that read and
                // the complete host-bound snapshot inside our child supervision.
                if (!result.block) return;
                const terminate = result.terminate;
                if (terminate !== undefined && typeof terminate !== 'boolean') invalid('tool_call terminate');
                const reason = result.reason ?? 'Blocked by Pi extension';
                return { terminate, reason: bounded(reason, 'tool_call reason', 262144, { controls: true }) };
              }
              if (event.startsWith('session_before_') || veto) unsupported(`${event} result`, 'wire cannot apply this event transformation or veto');
              // Pi ignores observation return values; never inspect them.
              // Retain only their presence for a detached callback's warning.
              return null;
            }),
          });
          store.controller.signal.throwIfAborted();
          if (!run.ran) {
            // A guard that never answered approved nothing. Pi waits for it
            // without a limit; octet ends the wait and refuses the tool.
            if (veto) return { action: 'deny', reason: this.issues.guardStalled(entry.factory) };
            continue;
          }
          result = run.value;
        } catch (error) {
          store.controller.signal.throwIfAborted(); this.assertSessionOwner(store);
          // Pi's packages/coding-agent/src/core/extensions/runner.ts:1096-1123
          // reports a throwing handler and continues. A callback's own code
          // is not a host outcome. Preserve genuine cancellation/owner refusals
          // and tracked mutations; never retry the callback or its effects.
          if (isHostError(error) && (error.code === -32800 || error.code === -32002) || store.errors.includes(error)) throw error;
          this.reportCallbackError(event, entry.factory, error);
          // Pi rethrows a tool_call handler's error, so later handlers don't run
          // and neither does the tool (packages/coding-agent/src/core/
          // agent-session.ts:783-796, extensions/runner.ts:1262-1280).
          if (veto) return { action: 'deny', reason: this.issues.guardFailed(entry.factory) };
          continue;
        }
        store.controller.signal.throwIfAborted();
        if (result != null) {
          store.toolTermination = result.terminate;
          return { action: 'deny', reason: result.reason };
        }
      }
      return { action: 'continue' };
    } finally { budget.finish(); }
  }
  // Pi's emitToolResult: handlers chain, a throwing handler is reported and
  // skipped, and content replaced without structuredContent drops the old one.
  async runToolResult(payload, store) {
    let event = { type: 'tool_result', toolName: payload.name, toolCallId: payload.tool_call_id,
      ...(payload.parent_tool_call_id == null ? {} : { parentToolCallId: payload.parent_tool_call_id }),
      input: payload.arguments, content: structuredClone(payload.pi_content ?? [{ type: 'text', text: payload.output }]),
      details: payload.metadata?.pi_details, ...(payload.structured_content === undefined ? {} : { structuredContent: payload.structured_content }), isError: payload.is_error,
      ...(payload.metadata?.pi_usage !== undefined ? { usage: structuredClone(payload.metadata.pi_usage) } : payload.usage ? { usage: { input: payload.usage.input_tokens, output: payload.usage.output_tokens, cacheRead: payload.usage.cache_read_tokens, cacheWrite: payload.usage.cache_write_tokens, totalTokens: payload.usage.total_tokens } } : {}) };
    const changed = new Set();
    const budget = new HookBudget(this, store, 'tool_result');
    for (const entry of [...this.events.get('tool_result') || []]) {
      store.controller.signal.throwIfAborted();
      const childStore = { ...store, factory: entry.factory };
      let result;
      const visible = structuredClone(event);
      try {
        const run = await budget.run(entry, childStore, () => this.scope.run(childStore, () => entry.handler(visible, createContext(this, childStore))));
        if (!run.ran) continue; // a stalled result observer must not hold the tool result
        result = run.value;
      }
      catch (error) {
        store.controller.signal.throwIfAborted(); this.assertSessionOwner(store);
        if (error?.code === -32800 || error?.code === -32002 || store.errors.includes(error)) throw error;
        this.reportCallbackError('tool_result', entry.factory, error); continue;
      }
      store.controller.signal.throwIfAborted();
      if (!result) continue;
      // Pi runner.ts:1190-1233 chains accepted results and isolates failures.
      const candidate = structuredClone(event), candidateChanged = new Set(changed);
      try {
        fields(result, ['content', 'details', 'structuredContent', 'isError', 'usage'], 'tool_result result');
        if (result.usage !== undefined) {
          fields(result.usage, ['input', 'output', 'cacheRead', 'cacheWrite', 'totalTokens', 'cost'], 'tool usage');
          for (const key of ['input', 'output', 'cacheRead', 'cacheWrite', 'totalTokens']) if (!Number.isSafeInteger(result.usage[key]) || result.usage[key] < 0) invalid(`tool usage ${key}`);
          fields(result.usage.cost, ['input', 'output', 'cacheRead', 'cacheWrite', 'total'], 'tool usage cost');
          for (const key of ['input', 'output', 'cacheRead', 'cacheWrite', 'total']) if (!Number.isFinite(result.usage.cost[key]) || result.usage.cost[key] < 0) invalid(`tool usage cost ${key}`);
          candidate.usage = plainJSON(result.usage, 'tool usage'); candidateChanged.add('usage');
        }
        if (result.content !== undefined) { candidate.content = result.content; candidateChanged.add('content'); if (result.structuredContent === undefined) { delete candidate.structuredContent; candidateChanged.delete('structuredContent'); } }
        if (result.details !== undefined) { candidate.details = result.details; candidateChanged.add('details'); }
        if (result.structuredContent !== undefined) { candidate.structuredContent = result.structuredContent; candidateChanged.add('structuredContent'); }
        if (result.isError !== undefined) { candidate.isError = Boolean(result.isError); candidateChanged.add('isError'); }
        if (result.content !== undefined) {
          if (Array.isArray(candidate.content) && candidate.content.every(part => part?.type === 'text')) textOnly(candidate.content);
          else validateToolContent(this, candidate.content);
        }
        if (result.details !== undefined) candidate.details = plainJSON(candidate.details, 'tool details', 65536, { omitUndefined: true });
        if (result.structuredContent !== undefined) candidate.structuredContent = plainJSON(candidate.structuredContent, 'structured content', 262144);
        event = candidate; changed.clear(); for (const key of candidateChanged) changed.add(key);
      } catch (error) {
        store.controller.signal.throwIfAborted(); this.assertSessionOwner(store);
        if (store.errors.includes(error)) throw error;
        this.reportCallbackError('tool_result', entry.factory, error, store.state);
      }
    }
    budget.finish();
    if (!changed.size) return undefined;
    return {
      ...(changed.has('content') ? { content: event.content.every(part => part.type === 'text') ? textOnly(event.content).map(part => part.text) : await toolContent(this, event.content, store) } : {}),
      ...(changed.has('structuredContent') ? { structured_content: plainJSON(event.structuredContent, 'structured content', 262144) } : {}),
      ...((changed.has('details') || changed.has('usage')) ? { metadata: { ...(payload.metadata ?? {}), ...(changed.has('details') ? { pi_details: plainJSON(event.details, 'tool details', 65536, { omitUndefined: true }) } : {}), ...(changed.has('usage') ? { pi_usage: event.usage } : {}) } } : {}),
      ...(changed.has('usage') ? { usage: { input_tokens: event.usage.input, output_tokens: event.usage.output, cache_read_tokens: event.usage.cacheRead, cache_write_tokens: event.usage.cacheWrite, cache_write_1h_tokens: 0, reasoning_tokens: 0, total_tokens: event.usage.totalTokens } } : {}),
      ...(changed.has('isError') ? { is_error: event.isError } : {}),
    };
  }
  // Pi shuts down without waiting for the extensions' startup hooks. A quit stops waiting for
  // the session_start still running (its handler carries on detached) so the quit's own
  // handlers run now, still in order; reload and the other replacements wait their turn.
  preemptStartup(params, store) {
    if (['reload', 'new', 'resume', 'fork'].includes(params.payload?.reason)) return;
    for (const other of this.active.values()) {
      if (other === store || other.hook !== 'session_start' || other.state !== store.state) continue;
      other.preempted = true;
      other.controller.abort(cancelled());
    }
  }
  queued(store, work, { holdOnCancel = false } = {}) {
    if (++this.hookQueued > 128) { this.hookQueued--; throw rpcError(-32012, 'bounds_exceeded ordered hook queue'); }
    const running = this.hookTail.then(() => { store.controller.signal.throwIfAborted(); return Promise.resolve().then(work); });
    const raced = cancellable(running, store.controller.signal);
    const result = holdOnCancel ? raced.catch(async error => {
      if (!store.controller.signal.aborted) throw error;
      try { await running; } catch { /* Preserve cancellation after the callback settles. */ }
      throw error;
    }) : raced;
    this.hookTail = result.catch(() => {});
    return result.finally(() => { this.hookQueued--; });
  }
  async invokeCallback(store, kind, factory, call) {
    store.userWait = new UserWait(() => { this.dispatcher.publish().catch(error => this.backgroundError(error)); });
    const callback = await this.dispatcher.begin(store, kind, this.entrypoint(factory), 30000);
    try { return await this.scope.run(store, call); }
    finally { await this.dispatcher.finish(callback); }
  }
  async dispatch(message, store) {
    const p = message.params;
    if (message.method === 'initialize') return this.initialize(p, store);
    if (!this.initialized) invalid('not initialized');
    if (message.method === 'hook/run' && this.admittedHooks?.has(p.hook) && !this.metadata().hooks.includes(p.hook) && !['session_start', 'session_end'].includes(p.hook)) {
      this.bind(p, store); return { disposition: { action: 'continue' }, context: [], notifications: [] };
    }
    if (message.method === 'ui/terminal-input/intercept') return this.terminalInput.dispatch(p, store);
    if (message.method === 'session/snapshot/prepare') {
      this.require('session_snapshot_transport_v1');
      return this.sessionTransport.prepare(p, store);
    }
    await this.sessionTransport?.hydrate(p, store);
    if (message.method === 'provider/stream') return prepareProviderStream(this, p, store);
    if (message.method === 'provider/delegate_http') return customProviderHttp(this, p);
    if (message.method === 'provider/delegate_http_chunk') return customProviderHttpChunk(this, p);
    if (message.method === 'provider/delegate_payload') return nativeProviderPayload(this, p);
    if (message.method === 'provider/delegate_event') return nativeProviderEvent(this, p);
    if (message.method === 'ui/autocomplete/complete') return commandCompletions(this, p, store);
    if (message.method === 'hook/run' && p.hook === 'resources_discover') return discoverResources(this, p, store);
    if (message.method === 'hook/run' && p.hook === 'provider_context') return projectContext(this, p, store);
    if (message.method === 'hook/run' && pipelineHooks.includes(p.hook)) return providerPipeline(this, p, store);
    if (message.method === 'hook/run' && sessionReplacementHooks.includes(p.hook)) return sessionReplacement(this, p, store);
    if (message.method === 'hook/run' && sessionOperationHooks.includes(p.hook)) return sessionOperation(this, p, store);
    if (message.method === 'hook/run' && modelTurnHooks.includes(p.hook)) return modelTurn(this, p, store);
    this.bind(p, store);
    if (message.method === 'transcript/render') return this.transcript.render(p, store);
    if (message.method === 'hook/run' && p.hook === 'before_prompt' && p.payload?.phase === 'input') {
      this.require('input_transform_v1');
      return this.queued(store, async () => ({ disposition: { action: 'continue' }, context: [], notifications: [],
        input_event: await transformInput(this, p.payload, store) }));
    }
    if (message.method === 'command/execute') {
      const cmd = this.commands.get(p.name); if (!cmd) invalid(`unknown command ${p.name}`);
      const opened = deferred(); store.detach = () => { store.detached = true; opened.resolve({ text: '', notifications: [], context: [] }); };
      store.factory = cmd.factory;
      const run = this.scope.run(store, async () => {
        // Negotiated transport support is not a foreground UI lease. Ordinary
        // headless commands must not acquire a composer before their handler.
        if (this.features.has('composer') && store.state.host.has_ui !== false) {
          const { text } = await this.hostCall('composer/get', {}, store);
          if (!this.ui.activeEditor(store)) store.state.host.composer_text = text;
        }
        // Pi awaits command handlers but ignores their return value.
        await this.invokeCallback(store, 'command', cmd.factory, () => cmd.definition.handler((p.arguments || []).join(' '), createContext(this, store)));
        await this.flush(store); return { text: '', notifications: [], context: [] };
      });
      run.catch(error => { if (store.detached && !store.controller.signal.aborted) this.backgroundError(error); });
      return Promise.race([run, opened.promise]);
    }
    if (message.method === 'shortcut/execute') {
      this.require('shortcuts');
      const meta = this.metadata().shortcuts.find(shortcut => shortcut.name === p.name);
      if (!meta) invalid(`unknown shortcut ${p.name}`);
      const shortcut = this.shortcuts.get(meta.key);
      store.factory = shortcut.factory;
      await this.invokeCallback(store, 'shortcut', shortcut.factory, () => shortcut.definition.handler(createContext(this, store)));
      await this.flush(store);
      return { text: '', notifications: [], context: [] };
    }
    if (message.method === 'tool/prepare_arguments') return prepareRegisteredArguments(this, p, store);
    if (message.method === 'tool/call') return withToolHost(this, store, async () => executeRegisteredTool(this, p, store,
      await createToolContext(this, p, store, createContext(this, store)), this.toolExecution(p.name)));
    if (message.method === 'hook/run' && p.hook === 'session_end') this.preemptStartup(p, store);
    if (message.method === 'hook/run') return this.queued(store, async () => {
      const events = Object.keys(hookEvents).filter(e => e !== 'input' && hookEvents[e] === p.hook);
      if (!this.metadata().hooks.includes(p.hook)) invalid(`unknown hook ${p.hook}`);
      let disposition = { action: 'continue' };
      const payload = p.payload || {};
      let systemPrompt, toolInput, customMessages = [];
      if (p.hook === 'session_start') {
        // Registered MCP servers connect before any handler runs; a server that
        // never answers must not hold session_start (and with it the prompt).
        const connect = new HookBudget(this, store, 'session_start'), startStore = { ...store };
        await connect.run(this.mcpStartup ??= { label: 'MCP servers' }, startStore, () => startMcpSession(this, startStore));
        connect.finish();
        // Pi emits project_trust before session_start and before trusted project
        // resources load; this is the matching point, and the earliest one where
        // a real foreground owner and UI exist. The event notifies only: native
        // trust is already decided and no handler result can change admission.
        // Pi awaits project_trust handlers before the UI starts, so a handler may ask the user (examples/extensions/
        // project-trust.ts opens a select dialog; pi dist/core/project-trust.js emitProjectTrustEvent). Octet's
        // startup holds session_start behind a 30 s deadline, so a handler still waiting (for the user) after a short
        // grace stops holding it: its dialog is a detached surface request (no settlement parent, as a detached
        // command's) and the handler finishes in the background.
        const trust = projectTrustEvent(this, { ...store, detached: true });
        let released = false;
        trust.catch(error => { if (released && !this.stopping) this.backgroundError(error); });
        await Promise.race([trust, new Promise(resolve => setTimeout(resolve, 250).unref())]);
        released = true;
      }
      if (p.hook === 'after_tool_call') {
        const toolResult = await this.runToolResult(payload, store);
        await this.flush(store);
        return { disposition, context: [], notifications: [], ...(toolResult ? { tool_result: toolResult } : {}) };
      }
      for (const event of events) {
        if (event === 'before_agent_start' && this.events.has(event)) {
          const before = await beforeAgentStart(this, payload, store);
          systemPrompt = before.systemPrompt;
          customMessages.push(...before.messages);
          continue;
        }
        // Pi hands handlers one mutable input; later handlers see earlier mutations.
        const value = p.hook === 'before_tool_call' ? { type: event, toolName: payload.name, toolCallId: payload.tool_call_id, ...(payload.parent_tool_call_id == null ? {} : { parentToolCallId: payload.parent_tool_call_id }), input: toolInput ??= structuredClone(payload.arguments ?? {}) }
          : p.hook === 'after_tool_call' ? { type: event, toolName: payload.name, input: payload.arguments, content: [{ type: 'text', text: payload.output }], isError: payload.is_error }
          : event === 'session_start' ? facade({ type: event, reason: payload.reason ?? 'startup',
            ...(payload.previousSessionFile === undefined ? {} : { previousSessionFile: payload.previousSessionFile }) }, `${event} event`)
          : event === 'session_shutdown' ? facade({ type: event,
            reason: ['reload', 'new', 'resume', 'fork'].includes(payload.reason) ? payload.reason : 'quit',
            ...(payload.targetSessionFile === undefined ? {} : { targetSessionFile: payload.targetSessionFile }) }, `${event} event`)
          : facade({ type: event, ...payload }, `${event} event`);
        disposition = await this.runEvent(event, value, store, { veto: p.hook === 'before_tool_call' });
        if (disposition.action === 'deny') break;
      }
      await this.flush(store);
      if (p.hook === 'before_prompt') rememberPrompt(store, { ...payload,
        system_prompt: this.features.has('committed_message_events_v1') ? systemPrompt ?? payload.system_prompt : undefined });
      if (p.hook === 'session_end' && store.state) await this.retire(store.state);
      const replaced = toolInput !== undefined && disposition.action === 'continue' && !isDeepStrictEqual(toolInput, payload.arguments ?? {});
      return { disposition, context: [], notifications: [], ...(customMessages.length ? { custom_messages: customMessages } : {}), ...(systemPrompt === undefined || systemPrompt === payload.system_prompt ? {} : { system_prompt: systemPrompt }),
        ...(replaced ? { arguments: plainJSON(toolInput, 'tool arguments', 1048576) } : {}), ...(store.toolTermination === undefined ? {} : { terminate: store.toolTermination }) };
    }, { holdOnCancel: true });
    if (message.method === 'tool/render') {
      const tool = this.tools.get(p.name); if (!tool) invalid('unknown renderer');
      const components = [];
      if (tool.definition.renderCall) components.push(tool.definition.renderCall(p.arguments, (await import('./theme.mjs')).theme));
      if (tool.definition.renderResult) components.push(tool.definition.renderResult({ content: [{ type: 'text', text: p.output }], details: p.details }, { expanded: false, isPartial: false, isError: p.is_error }, (await import('./theme.mjs')).theme));
      const { safeLines } = await import('./remote-ui.mjs');
      const text = components.flatMap(c => safeLines(c.render(80))).join('\n').replace(/\x1b\[[0-9;]*m/g, '');
      // This semantic wire intentionally has no ANSI. It cannot drive the TUI
      // transcript renderer; the host keeps it as provenance, never fake chrome.
      return { segments: [{ text, style_role: null }] };
    }
    throw rpcError(-32601, `unknown method ${message.method}`);
  }
  async notify(message) {
    const p = message.params;
    if (message.method === 'context/system_prompt_scope') {
      this.require('run_system_prompt_read_v1');
      fields(p, ['resource_owner', 'scope'], 'run system prompt scope');
      const state = this.states.get(ownerKey(p.resource_owner));
      const scope = bounded(p.scope, 'run system prompt scope', 256);
      if (state?.alive) state.promptReadScope = scope;
      return;
    }
    if (message.method === 'provider/infer_event') return registryInferenceEvent(this, p);
    if (message.method === 'provider/cancel') { cancelProviderStream(this, p.stream_id); return; }
    // Pi's isIdle: no agent run is active and nothing is compacting. Track it
    // from the host's own lifecycle notifications as they arrive, before any
    // queued delivery, so a hook running inside the run already sees it busy.
    const activity = { 'turn/started': ['runActive', true], 'turn/settled': ['runActive', false], 'compaction/started': ['compacting', true], 'compaction/settled': ['compacting', false] }[message.method];
    if (activity) {
      const tracked = p?.resource_owner ? this.states.get(ownerKey(p.resource_owner)) : this.foreground;
      if (tracked?.alive) {
        tracked[activity[0]] = activity[1];
        if (activity[0] === 'runActive') workingLoader(this, tracked).sync();
      }
    }
    // Advisory notifications cannot deliver a veto or a post-commit append
    // consumer. Actual Pi compaction callbacks now arrive as awaited hook/run.
    if (['compaction/started', 'compaction/settled'].includes(message.method)) return;
    if (message.method === 'ui/editor-state') {
      this.require('editor_handoff'); const state = this.foreground;
      // The host can publish its first composer snapshot before any request
      // has issued an owner. There is no retained context to update yet; the
      // first command/editor mount reads the current composer from the host.
      if (!state?.alive) return;
      if (!Number.isSafeInteger(p.revision) || p.revision < 0) invalid('editor state revision');
      if (state.editorRevision !== undefined && p.revision <= state.editorRevision) return;
      state.editorRevision = p.revision;
      const text = bounded(p.text, 'editor text', 262144);
      const editors = [...this.ui.surfaces.values()].filter(surface => surface.placement === 'editor' && surface.store.state === state);
      // This snapshot has no mount/input identity and is never a checkpoint ACK.
      // Even a late echo after the queue drains must not replace the local draft.
      // Genuine concurrent native mutations are arbitrated by the host fence.
      if (editors.length) return;
      state.host.composer_text = text;
      return;
    }
    if (message.method.startsWith('ui/')) { this.ui.handle(message.method, p); return; }
    if (message.method === 'context/updated') { this.updated(p); return; }
    let event = notificationEvents[message.method];
    let handler;
    if (message.method === 'shortcut/trigger') {
      this.require('shortcuts'); const meta = this.metadata().shortcuts.find(s => s.name === p.id);
      if (!meta) invalid('unknown shortcut trigger'); handler = this.shortcuts.get(meta.key);
    } else if (!event) throw rpcError(-32601, `unsupported_feature notification ${message.method}`);
    if (event) this.require(['turn/started', 'turn/settled', 'tool/started', 'tool/settled', 'tool/updated'].includes(message.method) ? 'lifecycle_events' : 'lifecycle_events_v2');
    const state = p.resource_owner ? this.states.get(ownerKey(p.resource_owner)) : this.foreground;
    // A lifecycle notification has no reply. An owner the adapter never bound (an
    // empty bridge subscribes to no hook, so the host never sends it session_start)
    // or one already retired has nothing to deliver to: refuse it quietly, as the
    // editor-state snapshot above does, rather than raising one user-visible
    // error per lifecycle event.
    if (!state?.alive) return;
    const store = { id: state.parent, state, controller: new AbortController(), pending: new Set(), errors: [], live: false, method: message.method,
      ...(message.method === 'turn/started' && state.promptReadScope ? { promptReadScope: state.promptReadScope } : {}) };
    if (message.method === 'turn/settled') delete state.promptReadScope;
    if (p.host) state.host = { ...state.host, ...p.host };
    if (message.method === 'model/selected' && p.model) state.host.model = p.model;
    if (message.method === 'reasoning/selected' && p.reasoning) state.host.reasoning = p.reasoning;
    return this.queued(store, async () => {
      if (handler) {
        store.factory = handler.factory;
        await this.invokeCallback(store, 'shortcut', handler.factory, () => handler.definition.handler(createContext(this, store)));
      } else {
        if (runMessageMethods.has(message.method)) await handleRunMessage(this, message.method, p, store);
        else {
          const fields = message.method.startsWith('tool/') ? toolLifecyclePayload(p, store, message.method) : p;
          await this.runEvent(event, facade({ type: event, ...fields }, `${event} event`), store);
          if (message.method === 'tool/settled' && p.result) await settleToolResult(this, store, p);
        }
        const following = followingEvents[message.method];
        // Pi 1.1 agent_settled says whether the run was cancelled.
        if (following) await this.runEvent(following, { type: following, aborted: p.outcome === 'cancelled' || p.outcome === 'interrupted' }, store);
      }
      await this.flush(store);
    });
  }
  cancel(id) {
    this.active.get(id)?.controller.abort(cancelled()); cancelCompactions(this, id); this.transport.cancel(id);
    this.ui.cancelParent(id).catch(e => this.backgroundError(e));
  }
  async receive(message) {
    if (message.method === 'status/collect' && message.params.liveness === true) {
      this.require(LIVENESS_FEATURE); fields(message.params, ['liveness'], 'dispatcher status');
      await this.transport.send({ jsonrpc: '2.0', id: message.id, result: { liveness: this.dispatcher.snapshot() } }); return;
    }
    if (message.method === '$/cancelRequest') { this.cancel(message.params.id); return; }
    if (message.method === 'shutdown') { await this.shutdown(message.id); return; }
    if (this.stopping) return;
    if (message.id === undefined) {
      try { await this.notify(message); } catch (error) { this.backgroundError(error); }
      return;
    }
    if (this.active.has(message.id)) throw rpcError(-32600, 'duplicate active request id');
    if (this.active.size >= this.maxConcurrent) {
      await this.transport.send({ jsonrpc: '2.0', id: message.id, error: { code: -32012, message: 'bounds_exceeded concurrent requests' } }); return;
    }
    const store = { id: message.id, method: message.method, hook: message.method === 'hook/run' ? message.params?.hook : undefined, controller: new AbortController(), pending: new Set(), errors: [], live: true, afterSettle: [] };
    this.active.set(message.id, store);
    if (message.method === 'initialize') this.initializationBarrier = deferred();
    let settlementError = rpcError(-32002, 'originating request did not complete');
    try {
      // The host can send its first command before the initialize write's
      // receipt arrives. Keep startup publication ahead of that command without
      // waiting for reverse registrations (whose replies the host must serve).
      if (message.method !== 'initialize') await this.initializationBarrier?.promise;
      let callback;
      if (this.features.has(LIVENESS_FEATURE) && !['initialize', 'hook/run', 'session/snapshot/prepare', 'command/execute', 'shortcut/execute'].includes(message.method)) {
        const factory = (this.commands.get(message.params.name) || this.tools.get(message.params.name))?.factory;
        store.userWait = new UserWait(() => { this.dispatcher.publish().catch(error => this.backgroundError(error)); });
        callback = await this.dispatcher.begin(store, message.method, factory === undefined ? this.namespace : this.entrypoint(factory), message.method === 'tool/call' ? 600000 : 30000);
      }
      let result;
      try { result = await withContextLimits(this.sessionTransport?.profile, () => this.scope.run(store, () => this.dispatch(message, store))); }
      finally { if (callback) await this.dispatcher.finish(callback); }
      if (this.sessionTransport && store.hook === 'provider_context') result = await this.sessionTransport.projection(result, store);
      store.controller.signal.throwIfAborted();
      // Arm the chain before this reply's write settles. The host may query
      // completions the moment it reads the line, and nothing here orders that
      // inbound request after the write callback.
      if (message.method === 'initialize') this.armAutocomplete();
      // No later reply may overtake the initialize epilogue: the host drops
      // extension-originated notices until it has read the initialize result
      // and subscribed, so the grouped startup notice is published only after
      // that write settles. Gating every later reply on the epilogue gives the
      // notice a total order without moving it ahead of the reply.
      if (message.method !== 'initialize') await this.initializeEpilogue;
      if (!this.stopping) {
        // A reply is also a barrier for anything already published: the host
        // may treat this response as evidence that earlier notices were
        // delivered, so flush pending extension-originated writes first.
        await this.issues.flush();
        const reply = this.transport.send({ jsonrpc: '2.0', id: message.id, result });
        if (message.method === 'initialize') {
          // Registration stays behind the reply so the query chain waits for
          // the host to have resolved the negotiated feature; the notice is
          // published last and the epilogue then resolves.
          this.initializeEpilogue = (async () => {
            try {
              await reply;
            } catch {
              return;
            }
            try {
              // The host decides what a crash means for tools from this, so it
              // must arrive before the first tool call rather than with it.
              this.dispatcher.publish().catch(error => this.backgroundError(error));
              this.registerAutocomplete();
              startProviderRegistration(this);
              this.reportStartupIssues();
            } catch (error) {
              this.backgroundError(error);
            }
          })();
        }
        await reply;
        settlementError = undefined;
        if (store.hook === 'session_start' && this.features.has('remote_ui') && store.state?.host.has_ui !== false
          && store.state?.alive && store.state === this.foreground) {
          // Pi starts with its built-in footer and restores it when cleared
          // (packages/coding-agent/src/modes/interactive/interactive-mode.ts:665-670,2638-2641).
          // Publish after startup's bounded presentation join, even if no slot
          // mounted. Like other chrome deliveries this cannot hold or fail a hook.
          this.transport.request('ui/chrome', { parent_request_id: store.id, resource_owner: store.state.owner,
            chrome: { kind: 'reconciled' } }, { signal: store.controller.signal, timeout: 2000 })
            .catch(error => { if (!this.stopping && store.state.alive) this.backgroundError(error); });
        }
        if (message.method === 'provider/stream') startProviderStream(this, message.params.stream_id);
      }
    } catch (error) {
      settlementError = error;
      if (!this.stopping) {
        if (message.method !== 'initialize') await this.initializeEpilogue;
        await this.issues.flush();
        await this.transport.send({ jsonrpc: '2.0', id: message.id, error: {
          code: store.controller.signal.aborted ? -32800 : (Number.isInteger(error.code) ? error.code : -32603),
          message: store.controller.signal.aborted ? 'request cancelled' : String(error?.message || error).slice(0, 4096),
          ...(!store.controller.signal.aborted && fallbackData(error) ? { data: fallbackData(error) } : {}),
        } });
      }
    } finally {
      if (message.method === 'initialize') this.initializationBarrier.resolve();
      this.sessionTransport?.settle(store, settlementError);
      store.live = false; this.active.delete(message.id); this.transport.settleParent(message.id);
      for (const task of store.afterSettle?.splice(0) ?? []) { try { task(); } catch (error) { this.backgroundError(error); } }
      settleCompactions(this, store, settlementError);
    }
  }
  async shutdown(id) {
    if (this.stopping) return;
    this.stopping = true;
    cancelProviderStream(this);
    retireCompactions(this, undefined, cancelled());
    retireChildSessions(this); this.uninstallChildren?.();
    for (const store of this.active.values()) store.controller.abort(cancelled());
    for (const state of this.states.values()) { retireWorkingLoader(state); this.transcript.retire(state); }
    this.timers.all(); await this.ui.shutdown();
    for (const state of this.states.values()) state.alive = false;
    try { await deadline(this.transport.send({ jsonrpc: '2.0', id, result: {} }), 750); await deadline(this.transport.idle(), 750); }
    finally {
      try { await deadline(this.transport.close(), 250); }
      finally { process.exit(0); }
    }
  }
  lost(error, eof) {
    cancelProviderStream(this);
    for (const state of this.states.values()) retireWorkingLoader(state);
    this.stopping = true; retireCompactions(this, undefined, error); this.timers.all(); retireChildSessions(this); this.uninstallChildren?.();
    for (const store of this.active.values()) store.controller.abort(cancelled());
    this.ui.shutdown().finally(() => { if (!eof) console.error(`[pi-compat transport] ${error.message}`); process.exit(eof ? 0 : 1); });
  }
}
