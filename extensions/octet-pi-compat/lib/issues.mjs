import { basename, dirname, extname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { humanizeExtensionName, packageDisplayName } from './api.mjs';
import { refusedAPI } from './errors.mjs';
import { PI_SUPPORTED_RANGE } from './pi-modules.mjs';

// Extension problems reach the chat as at most one short notice per severity:
// the extension's name (never its path), what happened, and the one thing to
// do. Paths and every full reason go to the log (stderr). Callback notices
// additionally have a process-lifetime (extension, event) ledger: reporting a
// problem does not unsubscribe the handler or change any fail-closed boundary.
//
// Severity separates a problem that takes an extension away ('error': it was
// skipped) from one that only degrades it ('warning').

// Diagnostics are plain text, never terminal instructions. Do not interpolate
// exception messages here: even an unsupported property name can be prompt data.
function display(value, maxBytes = 4096) {
  const plain = String(value).toWellFormed().replace(/[\x00-\x1f\x7f-\x9f\u2028\u2029]/gu,
    char => `\\u${char.charCodeAt(0).toString(16).padStart(4, '0')}`);
  if (Buffer.byteLength(plain) <= maxBytes) return plain;
  let result = '', bytes = 0;
  for (const char of plain) {
    bytes += Buffer.byteLength(char);
    if (bytes > maxBytes - 3) break;
    result += char;
  }
  return result + '…';
}

// A factory that stops with its own machine-readable code ("some_code: ...")
// is named by that code alone. A bare snake_case identifier carries no prompt
// text; everything after it stays redacted.
function reportedCode(text) {
  const code = /^([a-z][a-z0-9]*(?:_[a-z0-9]+)+)(?=[:\s]|$)/.exec(String(text))?.[1];
  return code && code.length <= 96 ? code : undefined;
}

// The npm package Node could not find, from the start of its own resolution
// error. Only a valid package name is taken: a path stays private, and other
// text cannot pass npm's naming rules.
function missingPackage(text) {
  const specifier = /^Cannot find (?:module|package) '([^'\s]+)'/.exec(String(text))?.[1];
  const name = specifier && /^(?:@[a-z0-9][a-z0-9._-]*\/)?[a-z0-9][a-z0-9._-]*(?=\/|$)/i.exec(specifier)?.[0];
  return name && name.length <= 214 ? name : undefined;
}
const needsPackage = name => ({ reason: `needs the npm package "${name}"`,
  next: 'Run npm install in the extension folder, or reinstall it.' });

const stalledFor = text => /setup did not finish within [0-9.]+ s/.exec(String(text))?.[0];

// `reason` follows the extension's name ("<name>: <reason>.") and `next` is the
// one action. Neither contains a path, an error message or an identifier a user
// could not act on, and both read the same for one extension or several.
export function loadIssue(failure) {
  const { entry, code, name, error = '' } = failure;
  const absent = missingPackage(error);
  let reason, next;
  if (error.startsWith('invalid_request reviewed factory changed:')) {
    reason = 'skipped: changed since review';
    next = 'Review the change, then run configure.mjs --reviewed again.';
  } else if (absent) {
    ({ reason, next } = needsPackage(absent));
    reason = `skipped: ${reason}`;
  } else if (code === 'ENOENT' || code === 'MODULE_NOT_FOUND' || code === 'ERR_MODULE_NOT_FOUND') {
    reason = 'skipped: a file is missing';
    next = 'Reinstall, or remove from your Pi settings.';
  } else if (name === 'FactoryStalled') {
    reason = `skipped: ${stalledFor(error) ?? 'still starting'}`;
    next = 'Check that its services are reachable, or disable.';
  } else if (code === 'EACCES' || code === 'EPERM') {
    reason = 'skipped: a file could not be read';
    next = 'Check file permissions, then restart octet.';
  } else if (code === -32030) {
    reason = 'skipped: needs Pi features octet does not provide';
    next = 'Disable, or run configure.mjs --reviewed --from-pi again.';
  } else if (code === -32031) {
    reason = 'skipped: needs a Pi install that is missing or unsupported';
    // The action states the range the shipped manifests compute, so adding a
    // Pi release cannot leave this notice naming an older one.
    next = `Install Pi ${PI_SUPPORTED_RANGE}, or disable.`;
  } else if (error.startsWith('invalid_request duplicate registration ')) {
    reason = 'skipped: conflicts with another extension';
    next = 'Disable one of the two, then restart octet.';
  } else if (code === -32601) {
    reason = 'skipped: uses an API octet does not support';
    next = 'Update octet or the extension, or disable.';
  } else if (name === 'SyntaxError' || error.startsWith('invalid_request default export must be a factory:')) {
    reason = 'skipped: invalid source';
    next = 'Update or fix the extension.';
  } else {
    reason = `skipped: failed while loading${reportedCode(error) ? ` ("${reportedCode(error)}")` : ''}`;
    next = 'Check dependencies and settings, or disable.';
  }
  // Pi packages/coding-agent/src/main.ts:812-815 reports extension load
  // failures as errors. A discarded factory is unavailable, not degraded.
  return { path: entry, level: 'error', reason, next };
}

// A factory left out of the mirror when the setup was captured: said once at
// start, with the one reason that is safe to show, never its raw error text.
export function excludedIssue({ entry, reason = '' }) {
  if (reason.startsWith('unsupported_feature ')) {
    return { path: entry, level: 'error', reason: 'left out: uses a Pi feature octet does not support',
      next: 'Update octet or the extension, or disable.' };
  }
  const absent = missingPackage(reason);
  if (absent) {
    const issue = needsPackage(absent);
    return { path: entry, level: 'error', reason: `left out: ${issue.reason}`, next: issue.next };
  }
  const code = reportedCode(reason);
  return { path: entry, level: 'error',
    reason: `left out: ${stalledFor(reason) ?? (code ? `failed with "${code}"` : 'could not be loaded')}`,
    next: 'Update or disable; octet tries again at the next start.' };
}

// The extension's own name: its package's, otherwise its file's (or its
// folder's, for an index file).
function nameOf(path) {
  try {
    const file = basename(String(path), extname(String(path)));
    return display(packageDisplayName(path) ?? humanizeExtensionName(file === 'index' ? basename(dirname(String(path))) : file), 64);
  } catch { return display(basename(String(path)), 64); }
}

const MAX_LINES = 4;

// Extensions with the same reason and action read as one line naming them all.
// What does not fit stays in the log, and the last line says so.
export function formatIssues(issues) {
  const groups = new Map();
  for (const issue of issues) {
    const key = JSON.stringify([issue.reason, issue.next]);
    const group = groups.get(key) ?? { names: [], issue };
    const name = issue.name === undefined ? nameOf(issue.path) : display(issue.name, 128);
    if (!group.names.includes(name)) group.names.push(name);
    groups.set(key, group);
  }
  const lines = [...groups.values()].map(({ names, issue }) => {
    const shown = names.length > 3 ? `${names.slice(0, 3).join(', ')} and ${names.length - 3} more` : names.join(', ');
    return `${shown}: ${issue.reason}. ${issue.next}`;
  });
  if (lines.length > MAX_LINES) lines.splice(MAX_LINES - 1, lines.length, `${lines.length - MAX_LINES + 1} more problems. See /extensions for details.`);
  return lines;
}

const SEVERITIES = ['error', 'warning'];

export class ExtensionIssues {
  constructor(runtime) {
    this.runtime = runtime; this.started = false;
    this.callbacks = new Set(); this.renderers = new Set(); this.background = new Set();
    this.toolCollisions = new Map(); this.startupToolCollisions = [];
    // Last extension-originated notice write, kept as an ordering barrier.
    this.pending = undefined;
  }
  publish(issues) {
    if (!issues.length) return;
    const runtime = this.runtime;
    for (const issue of issues) console.error(`[Extension issues] ${display(issue.path)}: ${issue.reason}. ${issue.next}`);
    if (runtime.stopping || runtime.transport.closed) return;
    // The host labels a negotiated source itself; without one the title carries it.
    const source = runtime.features.has('notification_source_v1') ? 'Pi extensions' : undefined;
    for (const level of SEVERITIES) {
      const group = issues.filter(issue => (issue.level ?? 'warning') === level);
      if (!group.length) continue;
      this.pending = runtime.transport.notify('notification', {
        level, title: '[Extension issues]', message: formatIssues(group).join('\n'), ...(source ? { source } : {}),
      }).catch(error => runtime.transport.fail(error));
    }
  }
  // Resolve once every notice published so far has been written to the host.
  // A later request reply must not overtake a notice the host has not seen.
  async flush() {
    while (this.pending) {
      const pending = this.pending;
      this.pending = undefined;
      await pending;
    }
  }
  inertRenderers() {
    const runtime = this.runtime;
    if (!runtime.features.has('remote_ui') || runtime.features.has('transcript_render_v1')) return [];
    const issues = [];
    for (const renderer of runtime.transcript.metadata()) {
      const path = runtime.config.extensions[renderer.factory];
      if (this.renderers.has(path)) continue;
      this.renderers.add(path);
      issues.push({ path, level: 'warning',
        reason: 'custom display not shown; the default view is used',
        next: 'Disable if you need the custom display.' });
    }
    return issues;
  }
  withheldTools(factory, names) {
    const path = this.runtime.entrypoint(factory), seen = this.toolCollisions.get(path) ?? new Set();
    const fresh = names.filter(name => !seen.has(name));
    if (!fresh.length) return;
    for (const name of fresh) seen.add(name);
    this.toolCollisions.set(path, seen);
    const issue = { path, name: packageDisplayName(path, true) ?? nameOf(path), level: 'warning',
      reason: `tools ${fresh.map(name => JSON.stringify(display(name, 128))).join(', ')} withheld: octet-subagents owns these names`,
      next: 'Other package tools and commands remain available.' };
    if (this.started) this.publish([issue]); else this.startupToolCollisions.push(issue);
  }
  startup() {
    if (this.started) return;
    this.started = true;
    this.publish([...(this.runtime.excludedFactories || []).map(excludedIssue), ...(this.runtime.loadFailures || []).map(loadIssue), ...this.inertRenderers(), ...this.startupToolCollisions]);
    this.startupToolCollisions = [];
  }
  // Called by the runtime after successful initialization or a late registration.
  reportInertRenderers() { if (this.started) this.publish(this.inertRenderers()); }
  firstEventIssue(event, path) {
    const key = JSON.stringify([path, event]);
    if (this.callbacks.has(key)) return false;
    this.callbacks.add(key); return true;
  }
  observation(event) {
    // Native model-end projection also feeds the message/agent-end mirror, even
    // without any direct Pi turn_end handler. Attribute every affected factory.
    const events = event === 'turn_end' ? [event, 'agent_end', 'message_start', 'message_update', 'message_end'] : [event];
    const paths = new Set(events.flatMap(name => (this.runtime.events.get(name) || []).map(entry => this.runtime.config.extensions[entry.factory])));
    // A pre-subscribed hook may have no Pi consumers at all. No native payload
    // or exception text enters either this fallback or an attributed notice.
    if (!paths.size) paths.add(fileURLToPath(new URL('./model-turns.mjs', import.meta.url)));
    this.publish([...paths].filter(path => this.firstEventIssue(event, path)).map(path => ({ path, level: 'warning',
      reason: `${display(event, 128)} data was unavailable, so some activity was missed`,
      next: 'Update octet if this keeps happening.' })));
  }
  contextIssue(event, path, state) {
    if (!state || !['context', 'context_with_system'].includes(event)) return this.firstEventIssue(event, path);
    if (!state.alive) return false; // Detached late callbacks cannot revive a retired notice ledger.
    const seen = state.contextFailureNotices ??= new Set();
    if (seen.has(path)) return false;
    // Factory configuration bounds distinct paths; cap even if it is replaced.
    if (seen.size < 1024) seen.add(path);
    return true;
  }
  // A handler outlived its budget and the hook stopped waiting for it. One
  // notice per extension and event; the handler itself keeps running. Each item
  // is [path, milliseconds the hook actually waited].
  slow(event, items, state) {
    this.publish(items.filter(([path]) => ['context', 'context_with_system'].includes(event)
      ? this.contextIssue(event, path, state) : this.firstEventIssue(`slow:${event}`, path)).map(([path, milliseconds]) => ({ path, level: 'warning',
      reason: `${display(event, 128)} hook took over ${Math.round(milliseconds / 100) / 10} s${event === 'tool_call' ? ', so the tool did not run' : ' and was skipped this time'}`,
      next: event === 'tool_call' ? 'Update or disable if this keeps happening.' : 'If status or prompt additions are missing, update or disable.' })));
  }
  // Once per extension: the result itself was fine, only its usage was not.
  unreadableUsage(factory) {
    const path = this.runtime.config.extensions[factory];
    if (!this.firstEventIssue('tool usage', path)) return;
    this.publish([{ path, level: 'warning', reason: 'a tool reported model usage that octet could not read, so it was not counted', next: 'Update the extension if you need the full count.' }]);
  }
  // What the model reads when a guard could not approve its tool call. The
  // handler's own error text stays out, unlike in Pi: it can hold private data.
  guardFailed(factory) { return `The "${nameOf(this.runtime.config.extensions[factory])}" extension failed while checking this tool call, so the tool did not run.`; }
  guardStalled(factory) { return `The "${nameOf(this.runtime.config.extensions[factory])}" extension did not finish checking this tool call in time, so the tool did not run.`; }
  callback(event, factory, error, state) {
    const path = this.runtime.config.extensions[factory];
    if (!this.contextIssue(event, path, state)) return;
    // A -32601 refusal can be about an API member this bridge or the host owns
    // (a host method, a Pi context member the hook called). Say which one: the
    // hook event alone does not tell a user what to update. A refusal about a
    // member the extension merely probed is not tagged, and its name stays in
    // the log (see lib/errors.mjs namedAPI).
    const api = refusedAPI(error), hook = display(event, 128);
    const effect = event === 'tool_call' ? 'so the tool did not run' : 'so the hook was skipped';
    const reason = api
      ? `${hook} hook needs ${display(api, 96)}, which octet does not provide, ${effect}`
      : error?.code === -32601
        ? `${hook} hook called an API octet does not support, ${effect}`
        : event === 'tool_call' ? `${hook} hook failed, ${effect}` : `${hook} hook failed and was skipped`;
    const next = error?.code === -32601 ? 'Update octet or the extension, or disable.' : 'Update or disable if this keeps happening.';
    this.publish([{ path, level: 'warning', reason, next }]);
  }
  // A failure with no extension to name. One line, once per distinct message;
  // the full text is in the log.
  backgroundError(error) {
    const full = String(error?.message || error).slice(0, 4096);
    console.error(`[pi-compat] ${full}`);
    const summary = display(full.split('\n', 1)[0].replace(/(?:file:\/\/)?\/(?:[^\s/'"]+\/)+/g, ''), 160);
    const runtime = this.runtime;
    // Late work that lost its already-finished parent request is a lifecycle
    // race with nothing for the user to do; the log above keeps the cause.
    if (/^(?:parent settled|active numeric parent_request_id required)/.test(summary)) return;
    if (this.background.has(summary) || this.background.size >= 32 || runtime.stopping || runtime.transport.closed) return;
    this.background.add(summary);
    runtime.transport.notify('notification', { level: 'error', title: 'Pi compatibility error', message: `${summary} (details: /extensions)` })
      .catch(failure => runtime.transport.fail(failure));
  }
}
