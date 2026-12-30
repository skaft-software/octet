#!/usr/bin/env node
import './lib/runtime-prerequisites.mjs';
import { spawn, spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, renameSync, rmSync, statSync, writeFileSync, existsSync } from 'node:fs';
import { homedir, tmpdir } from 'node:os';
import { basename, join, resolve, sep } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { createHash } from 'node:crypto';
import { isDeepStrictEqual } from 'node:util';
// Delay linking adapter dependencies until the runtime prerequisite has passed.
const { startupCacheDirectory, enableModuleCompileCache } = await import('./lib/startup-cache.mjs');
enableModuleCompileCache();
const { hookEvents } = await import('./lib/api.mjs');
const { BUILTIN_TOOL_NAMES } = await import('./lib/tools.mjs');
const { locateInstalledPi, scanPiImportGaps } = await import('./lib/installed-pi.mjs');
const { createJiti } = await import('./lib/jiti-resolve-cache.mjs');
const { emulatedPiAliases, typeboxAliases } = await import('./lib/pi-modules.mjs');
const { discoverPiSetup, MAX_RESOURCE_PATHS, MAX_RESOURCE_PATH_BYTES, resolveThemeFile } = await import('./lib/pi-setup.mjs');
const { readPiTheme } = await import('./lib/theme-palette.mjs');
const { tracePhase } = await import('./lib/startup-trace.mjs');
const { startTransformWarmup } = await import('./lib/transform-warmup.mjs');
const { nativeEsmAvailable, nativeIneligibleReason, nativeLikelyDeclines } = await import('./lib/native-esm.mjs');
const { reviewedSourceHashes: hashReviewedSources } = await import('./lib/runtime.mjs');
const { sharedSourceFingerprints } = await import('./lib/source-fingerprints.mjs');
// Unchanged files are not re-read (persisted stat fingerprints); see source-fingerprints.mjs.
const reviewedSourceHashes = entry => hashReviewedSources(entry, { fingerprints: sharedSourceFingerprints() });
const { checkThemeImportOutput, planThemeImport, themeImportLaunchHint, writeThemeImport } = await import('./lib/theme-import.mjs');

// Importing a factory executes arbitrary user code. Never perform implicit
// discovery or change host trust/enablement. The caller must explicitly review
// the supplied factories and request this local registration capture.
const root = fileURLToPath(new URL('.', import.meta.url));
// Runs the review-only registration capture for explicit entrypoints, each on
// its recorded route ('shims' = octet's emulated path, 'installed' = the
// installed Pi). Bounded by time and output; never touches host state.
function captureConfig(dir, extensions, routes, { piAgentDir, piTheme, nativeSources }) {
  const config = join(dir, 'bridge.json');
  // Probes/capture see the exact planned colors before publication. A failed
  // capture must not overwrite an existing import's palette files.
  const themePath = piTheme?.json === undefined ? piTheme?.path : join(dir, 'theme.json');
  if (piTheme?.json !== undefined) writeFileSync(themePath, piTheme.json, { mode: 0o600 });
  // The reviewed closure digests let the capture runner load plain-ESM factories
  // natively (each served file is checked against its digest; lib/native-esm.mjs).
  writeFileSync(config, JSON.stringify({ extensions, extension_runtimes: routes,
    ...(nativeSources ? { native_esm_sources: nativeSources } : {}),
    ...(piAgentDir ? { pi_agent_dir: piAgentDir } : {}),
    ...(piTheme ? { pi_theme: { name: piTheme.name, path: themePath } } : {}) }));
  return config;
}
function capture(extensions, routes = {}, { cwd = process.cwd(), env = process.env, piAgentDir, piTheme, cacheDir, nativeSources } = {}) {
  const dir = mkdtempSync(join(tmpdir(), 'octet-pi-capture-'));
  try {
    const config = captureConfig(dir, extensions, routes, { piAgentDir, piTheme, nativeSources });
    // The review capture runs every reviewed factory once, so it warms the
    // runtime's own transform cache: the first real launch must not pay a cold
    // factory transform. `cacheDir` is pinned in the generated entrypoint's
    // environment so automatic per-launch manifests share this same cache.
    return spawnSync(process.execPath, [join(root, 'runner.mjs'), '--config', config, '--inspect'],
      { cwd, env: cacheDir ? { ...env, OCTET_PI_COMPAT_CACHE: cacheDir } : env,
        encoding: 'utf8', timeout: 15000 + 2000 * extensions.length, maxBuffer: 4194304 });
  } finally { rmSync(dir, { recursive: true, force: true }); }
}
export function configure({ output, extensions, reviewed, overwrite = false, providerCredentials = false, routes = {}, cwd = process.cwd(), env = process.env, piAgentDir, piTheme, themePaths = [], mirrorPiSetup = false, expectedSourceHashes, piSetupFingerprint, mirrorExcluded = [], capturedRegistrations, captureCacheDir }) {
  if (!reviewed) throw new Error('Factory execution requires --reviewed (review every entrypoint and its imports first)');
  output = resolve(output);
  captureCacheDir ??= mirrorCacheDirectory(env);
  if (basename(output) !== 'octet-pi-compat') throw new Error('--output direct-child directory must be named octet-pi-compat');
  if ((!extensions.length && !mirrorPiSetup) || extensions.length > 64) throw new Error('Supply 1..64 explicitly reviewed entrypoints');
  extensions = extensions.map(p => realpathSync(resolve(p)));
  if (new Set(extensions).size !== extensions.length) throw new Error('Duplicate entrypoint');
  for (const name of ['extension.toml', 'bridge.json']) if (!overwrite && existsSync(join(output, name))) throw new Error(`${name} exists; use --overwrite after reviewing the changed catalog`);
  piAgentDir = resolve(piAgentDir ?? env.OCTET_PI_AGENT_DIR ?? env.PI_CODING_AGENT_DIR ?? join(homedir(), '.pi', 'agent'));
  const runner = join(root, 'runner.mjs');
  routes = Object.fromEntries(Object.entries(routes).map(([entry, route]) => [realpathSync(entry), route]));
  // Hash once per launch: a mirror prepared by `mirrorPreparation` already
  // hashed this closure, so its digests are carried forward instead of walking
  // the closure again. The one integrity check that matters runs in the runner
  // immediately before each factory import. Without carried digests (a direct
  // configure call) the closure is hashed here, once, and re-checked after capture.
  const carried = mirrorPiSetup && expectedSourceHashes && extensions.every(entry => expectedSourceHashes[entry]);
  const entrypoint_sources = mirrorPiSetup
    ? Object.fromEntries(extensions.map(entry => [entry, carried ? expectedSourceHashes[entry] : reviewedSourceHashes(entry)])) : undefined;
  if (mirrorPiSetup && expectedSourceHashes && !extensions.every(entry => isDeepStrictEqual(expectedSourceHashes[entry], entrypoint_sources[entry]))) {
    throw new Error('reviewed factory sources changed since mirror preparation; prepare and review again');
  }
  let registrations = capturedRegistrations && structuredClone(capturedRegistrations);
  const capturedHere = !registrations;
  if (!registrations) {
    const captured = capture(extensions, routes, { cwd, env, piAgentDir, piTheme, cacheDir: captureCacheDir });
    if (captured.error || captured.status !== 0) throw new Error(`registration capture failed: ${captured.error?.message || captured.stderr.slice(-4096)}`);
    const skippedAtCapture = captured.stderr.split('\n').filter(line => line.startsWith('[pi-compat] skipped '));
    if (skippedAtCapture.length) throw new Error(`registration capture skipped extensions:\n${skippedAtCapture.join('\n').slice(0, 4096)}`);
    const frames = captured.stdout.trim().split('\n').map(line => JSON.parse(line));
    if (frames.length !== 1 || !frames[0].result) throw new Error('registration capture must return one bounded RPC metadata frame');
    registrations = frames[0].result;
  }
  capturedRegistrations = structuredClone(registrations);
  const builtinOverrides = [...new Set(registrations.tools.map(tool => tool.name)
    .filter(name => builtinTools.has(name)))].sort();
  // Reviewed factories may subscribe later. Reserve the real mapped hook
  // channels up front; callbacks remain local and initially inert. Provider
  // wire hooks are an exception: while subscribed, the host refuses
  // extension-registered (host stream transport) providers. Resource discovery
  // also requires a complete native consumer. Every configured bridge reserves
  // it so current enabled Pi palettes refresh at startup and reload.
  const captureOnly = new Set(['before_provider_request', 'before_provider_headers', 'after_provider_response', 'resources_discover']);
  const subscribed_hooks = [...new Set(Object.values(hookEvents))]
    .filter(hook => !captureOnly.has(hook) || registrations.hooks.includes(hook) || hook === 'resources_discover').sort();
  registrations.hooks = subscribed_hooks;
  const entrypoint_sha256 = Object.fromEntries(extensions.map(entry => [entry, createHash('sha256').update(readFileSync(entry)).digest('hex')]));
  if (entrypoint_sources && capturedHere && !carried && !extensions.every(entry => isDeepStrictEqual(entrypoint_sources[entry], reviewedSourceHashes(entry)))) throw new Error('reviewed factory sources changed during capture; configure again');
  if (mirrorPiSetup && expectedSourceHashes && !extensions.every(entry => isDeepStrictEqual(expectedSourceHashes[entry], entrypoint_sources[entry]))) {
    throw new Error('reviewed factory sources changed during capture; prepare and review again');
  }
  const config = { extensions, entrypoint_sha256, registrations, subscribed_hooks,
    ...(mirrorPiSetup ? { mirror_pi_setup: true, entrypoint_sources, ...(piSetupFingerprint ? { pi_setup_fingerprint: piSetupFingerprint } : {}) } : {}),
    ...(mirrorPiSetup && mirrorExcluded.length ? { mirror_excluded: mirrorExcluded } : {}),
    ...(Object.keys(routes).length ? { extension_runtimes: routes } : {}),
    ...(piAgentDir ? { pi_agent_dir: piAgentDir } : {}),
    ...(!mirrorPiSetup && piTheme ? { pi_theme: { name: piTheme.name, path: piTheme.path, native_name: piTheme.selector, native_path: piTheme.nativePath } } : {}),
    ...(themePaths.length ? { pi_theme_paths: themePaths } : {}) };
  const quoted = value => JSON.stringify(value);
  const list = values => `[${values.map(quoted).join(', ')}]`;
  const shortcuts = registrations.shortcuts.map(shortcut => `{ name = ${quoted(shortcut.name)}, key = ${quoted(shortcut.key)}, description = ${quoted(shortcut.description)} }`);
  // The manifest requires a typed default and TOML has no null. A flag registered
  // without one reads as the type's zero value, as in lib/api.mjs registerFlag.
  const flagDefault = flag => flag.default === undefined ? ({ boolean: false, string: '', integer: 0 }[flag.type]) : flag.default;
  const flags = registrations.flags.map(flag => `{ name = ${quoted(flag.name)}, type = ${quoted(flag.type)}, default = ${quoted(flagDefault(flag))}${flag.description ? `, description = ${quoted(flag.description)}` : ''} }`);
  const manifest = [
    'name = "octet-pi-compat"', 'version = "0.1.0"', 'api_version = "0.4"',
    'description = "Optional reviewed Pi factories; Rust owns the agent and terminal"', '',
    '[entrypoint]', `command = ${quoted(realpathSync(process.execPath))}`,
    `args = ${list([runner, '--config', join(output, 'bridge.json')])}`, '',
    ...(captureCacheDir ? ['[entrypoint.env]', `OCTET_PI_COMPAT_CACHE = ${quoted(resolve(captureCacheDir))}`, ''] : []),
    '# Trusted factories retain normal OS authority. Declarations are consent metadata, not a sandbox.',
    '[capabilities]', 'filesystem = "unrestricted"', 'process = true', 'network = true',
    'system_prompt = true',
    ...(providerCredentials ? ['provider_credentials = true'] : []),
    ...(builtinOverrides.length ? [`builtin_tool_overrides = ${list(builtinOverrides)}`] : []), '',
    '[contributes]', `tools = ${list(registrations.tools.map(t => t.name))}`,
    `commands = ${list(registrations.commands.map(c => c.name))}`, `hooks = ${list(registrations.hooks)}`,
    `tool_renderers = ${list(registrations.tool_renderers)}`,
    ...(shortcuts.length ? [`shortcuts = [\n  ${shortcuts.join(',\n  ')},\n]`] : []),
    'notifications = true', 'confirmations = true', 'providers = true',
    ...(flags.length ? [`flags = [\n  ${flags.join(',\n  ')},\n]`] : []), '',
  ].join('\n');
  mkdirSync(output, { recursive: true, mode: 0o700 });
  writeFileSync(join(output, 'bridge.json'), JSON.stringify(config, null, 2) + '\n', { mode: 0o600 });
  writeFileSync(join(output, 'extension.toml'), manifest, { mode: 0o600 });
  return { output, registrations, config, capturedRegistrations };
}

// Mirror resources remain read-only and dynamic. Executable sources, routes and
// static registrations are captured at explicit review, just like snapshots.
// New/changed factories need a fresh review, never an expanded startup grant.
const providerWireHooks = new Set(['before_provider_request', 'before_provider_headers', 'after_provider_response']);
export const MIRROR_SUBSCRIBED_HOOKS = Object.freeze([...new Set(Object.values(hookEvents))]
  .filter(hook => !providerWireHooks.has(hook)).sort());

const mirrorReviewSchema = 'octet.pi-setup-mirror/v1';
function mirrorPreparation({ output, cwd = process.cwd(), env = process.env, projectTrusted = false } = {}) {
  if (!output) throw new Error('--output is required');
  output = resolve(output);
  if (basename(output) !== 'octet-pi-compat') throw new Error('--output direct-child directory must be named octet-pi-compat');
  checkThemeImportOutput(output, true);
  const agentDir = resolve(env.OCTET_PI_AGENT_DIR || env.PI_CODING_AGENT_DIR || join(homedir(), '.pi', 'agent'));
  cwd = resolve(cwd);
  projectTrusted = projectTrusted === true;
  const setup = discoverPiSetup({ agentDir, env, cwd, projectTrusted });
  const sourceHashes = {}, unreviewable = [];
  for (const entry of setup.extensions) {
    try { sourceHashes[entry] = reviewedSourceHashes(entry); }
    catch (error) { unreviewable.push({ entry, reason: String(error?.message || error).slice(0, 512) }); }
  }
  sharedSourceFingerprints().flush();
  const extensions = setup.extensions.map(entry => ({
    path: entry,
    sources: sourceHashes[entry] ? Object.entries(sourceHashes[entry]).map(([path, sha256]) => ({ path, sha256 })) : [],
    reviewable: !!sourceHashes[entry],
  }));
  const base = {
    schema: mirrorReviewSchema, output, cwd, agentDir, projectTrusted,
    overwriteRequired: ['extension.toml', 'bridge.json', 'octet-config.toml'].some(name => existsSync(join(output, name))),
    extensions,
    resources: { skills: setup.skillsPaths, prompts: setup.promptsPaths, themes: setup.themesPaths,
      keybindings: setup.keybindingsPath, context: setup.contextPath },
    defaults: { theme: setup.defaultTheme, thinkingLevel: setup.defaultThinkingLevel, model: setup.defaultModel },
    diagnostics: setup.diagnostics, unreviewable, resourceLimitsExceeded: setup.resourceLimitsExceeded,
  };
  const fingerprint = createHash('sha256').update(JSON.stringify(base)).digest('hex');
  return { review: { ...base, fingerprint }, setup, sourceHashes, output, agentDir };
}

/** What a terminal user reviews before a mirror runs any factory: the exact
 * factories and resources plus the fingerprint that binds the next run to them. */
export function mirrorReviewPrompt(review, { strict = false } = {}) {
  const lines = ['--mirror runs the factories below with your permissions. Review them, then rerun with the fingerprint that binds this review:'];
  for (const item of review.extensions.slice(0, 64)) lines.push(`  factory  ${item.path}${item.reviewable ? '' : ' (not reviewable)'}`);
  for (const kind of ['skills', 'prompts', 'themes']) for (const path of review.resources[kind].slice(0, 32)) lines.push(`  ${kind.padEnd(8)} ${path}`);
  for (const kind of ['keybindings', 'context']) if (review.resources[kind]) lines.push(`  ${kind.padEnd(8)} ${review.resources[kind]}`);
  for (const message of review.diagnostics.slice(0, 16)) lines.push(`  note     ${message}`);
  const args = ['--reviewed', '--from-pi', '--mirror', '--output', JSON.stringify(review.output),
    ...(review.projectTrusted ? ['--project-trusted'] : []), ...(strict ? ['--strict'] : []),
    '--expected-fingerprint', review.fingerprint];
  lines.push(`Then run: node ${JSON.stringify(join(root, 'configure.mjs'))} ${args.join(' ')}`);
  return lines.join('\n').slice(0, 16384);
}

/** Read-only preparation for native Settings. Returns the exact setup and
 * bounded relative-import hashes that a later reviewed mirror must match. */
export function preparePiMirror(options = {}) {
  return mirrorPreparation(options).review;
}

// The automatic mirror prepares at every start, before octet's first frame.
// Probing each factory in its own process and then capturing all of them takes
// seconds on a real setup, so an unchanged setup reuses its last routes and
// captured registrations. The key covers everything those depend on: the
// reviewed setup and factory sources, this adapter, Node, the installed Pi and
// the environment factories run with.
const MIRROR_CACHE_SCHEMA = 'octet.pi-mirror-cache/v1';
const MAX_MIRROR_CACHE_BYTES = 8 * 1024 * 1024;
let adapterIdentityCache;
function adapterIdentity() {
  if (adapterIdentityCache) return adapterIdentityCache;
  const hash = createHash('sha256');
  const walk = (dir, top) => {
    for (const name of readdirSync(dir).sort()) {
      if (name.startsWith('.') || name === 'node_modules' || name === 'test') continue;
      const path = join(dir, name), stat = statSync(path);
      if (stat.isDirectory()) { if (!top || ['lib', 'shims', 'child-sdk'].includes(name)) walk(path, false); }
      else hash.update(`${path}\0${stat.size}\0${stat.mtimeMs}\n`);
    }
  };
  walk(root, true);
  return (adapterIdentityCache = hash.digest('hex'));
}
// One process captures every factory on octet's own path. With several
// factories each failure is isolated and named on stderr, so this one run
// settles the common case that probing each factory separately took seconds
// for. `undefined` when the capture itself failed: probe as before.
// Phase attribution on the shared OCTET_STARTUP_TRACE channel (off by default).
const phase = name => tracePhase(`pi_mirror.${name}`);
async function captureCombined(extensions, options) {
  if (!extensions.length) return undefined;
  let entries, routes, warmup;
  try {
    entries = extensions.map(entry => realpathSync(entry));
    phase('capture.begin');
    warmup = options.cacheDir && options.warmFiles?.length ? startTransformWarmup(options.warmFiles, join(options.cacheDir, 'jiti')) : undefined;
    const jiti = createJiti(import.meta.url, { alias: { ...typeboxAliases(), ...emulatedPiAliases() },
      moduleCache: true, tryNative: false, ...(options.cacheDir ? { fsCache: join(options.cacheDir, 'jiti') } : {}) });
    routes = Object.fromEntries(await Promise.all(entries.map(async entry => {
      const gaps = await scanPiImportGaps(entry, jiti);
      return [entry, gaps.missing.length || gaps.subpaths.length || gaps.direct_tools.length ? 'installed' : 'shims'];
    })));
    phase('scan.done');
    // Capture imports (so transforms) every factory serially; overlapping it with
    // the warm-up only duplicates the transforms and slows both. Wait for the
    // warm-up, which runs at full width, so the capture is all cache hits.
    await warmup?.done;
    phase('warm.done');
  } catch { warmup?.stop(); return undefined; }
  const captured = capture(entries, routes, options);
  phase('runner.done');
  if (captured.error && entries.length === 1) throw new Error(`registration capture failed: ${captured.error.message}`);
  if (captured.error || captured.status !== 0) {
    if (entries.length !== 1) return undefined;
    const error = captured.stderr.trim().split('\n')[0]?.replace(/^\[pi-compat startup\] /, '') || `exit ${captured.status}`;
    return { skipped: new Map([[extensions[0], error]]), routes, singleFailure: true };
  }
  const skipped = new Map();
  for (const line of captured.stderr.split('\n')) {
    if (!line.startsWith('[pi-compat] skipped ')) continue;
    const rest = line.slice('[pi-compat] skipped '.length);
    const index = entries.findIndex(entry => rest.startsWith(`${entry}: `));
    if (index < 0) return undefined;
    skipped.set(extensions[index], rest.slice(entries[index].length + 2));
  }
  try {
    const frames = captured.stdout.trim().split('\n').map(line => JSON.parse(line));
    if (frames.length !== 1 || !frames[0].result) return undefined;
    return { registrations: frames[0].result, skipped, routes };
  } catch { return undefined; }
}

// The startup cache of the environment the mirror runs for: an explicit
// OCTET_PI_COMPAT_CACHE there wins, as it does for the runtime.
function mirrorCacheDirectory(env) {
  if (!env.OCTET_PI_COMPAT_CACHE) return startupCacheDirectory();
  try { mkdirSync(env.OCTET_PI_COMPAT_CACHE, { recursive: true, mode: 0o700 }); return env.OCTET_PI_COMPAT_CACHE; } catch { return undefined; }
}
function mirrorCache(prepared, { env, activeNativeTools, strict, providerCredentials }) {
  const directory = mirrorCacheDirectory(env);
  if (!directory) return undefined;
  const { output, overwriteRequired, fingerprint, ...review } = prepared.review;
  let piVersion = null;
  try { piVersion = readFileSync(join(prepared.agentDir, 'install', 'current-version'), 'utf8'); } catch { /* no installed Pi */ }
  const key = createHash('sha256').update(JSON.stringify({ schema: MIRROR_CACHE_SCHEMA, review, adapter: adapterIdentity(),
    node: [process.execPath, process.version], piVersion, env: Object.entries(env).sort(([a], [b]) => a < b ? -1 : a > b ? 1 : 0),
    activeNativeTools: [...activeNativeTools].sort(), strict, providerCredentials })).digest('hex');
  // One file per Pi home and workspace: a changed setup replaces its entry.
  const slot = createHash('sha256').update(JSON.stringify([prepared.agentDir, review.cwd, review.projectTrusted])).digest('hex').slice(0, 32);
  const file = join(directory, `pi-mirror-${slot}.json`);
  return {
    read() {
      try {
        if (statSync(file).size > MAX_MIRROR_CACHE_BYTES) return undefined;
        const entry = JSON.parse(readFileSync(file, 'utf8'));
        if (entry?.schema !== MIRROR_CACHE_SCHEMA || entry.key !== key || !Array.isArray(entry.routed)
            || !entry.registrations || typeof entry.registrations !== 'object'
            || entry.routed.some(item => typeof item?.entry !== 'string' || ![null, 'shims', 'installed'].includes(item.route ?? null))) return undefined;
        return entry;
      } catch { return undefined; }
    },
    write({ routed, registrations }) {
      try {
        const text = JSON.stringify({ schema: MIRROR_CACHE_SCHEMA, key, routed, registrations });
        if (Buffer.byteLength(text) > MAX_MIRROR_CACHE_BYTES) return;
        const temporary = `${file}.${process.pid}.tmp`;
        writeFileSync(temporary, text, { mode: 0o600 });
        renameSync(temporary, file);
      } catch { /* the cache is an optimization; the mirror already succeeded */ }
    },
  };
}

export async function configureMirror({ output, reviewed, expectedFingerprint, overwrite = false, providerCredentials = false, cwd = process.cwd(), env = process.env, log = console.log, projectTrusted = false, activeNativeTools = new Map(), strict = false, cache = false }) {
  if (!reviewed) throw new Error('Mirroring your Pi setup runs its enabled factories with your permissions; pass --reviewed to accept');
  output = resolve(output);
  if (basename(output) !== 'octet-pi-compat') throw new Error('--output direct-child directory must be named octet-pi-compat');
  for (const name of ['extension.toml', 'bridge.json']) if (!overwrite && existsSync(join(output, name))) throw new Error(`${name} exists; use --overwrite after reviewing the changed mirror`);
  checkThemeImportOutput(output, overwrite);
  phase('prepare.begin');
  const prepared = mirrorPreparation({ output, cwd, env, projectTrusted });
  phase('prepare.done');
  if (expectedFingerprint !== undefined && (typeof expectedFingerprint !== 'string' || !/^[a-f0-9]{64}$/.test(expectedFingerprint) || expectedFingerprint !== prepared.review.fingerprint)) {
    throw new Error('Pi setup changed since preparation; prepare and review again before running factories');
  }
  if (prepared.review.resourceLimitsExceeded.length) throw new Error(`mirror preparation exceeds resource bounds (${MAX_RESOURCE_PATHS} paths / ${MAX_RESOURCE_PATH_BYTES} bytes); no partial mirror configured:\n${prepared.review.resourceLimitsExceeded.map(item => `${item.kind}: ${item.actual} exceeds ${item.limit} (${item.dimension})`).join('\n').slice(0, 4096)}`);
  if (prepared.review.unreviewable.length) throw new Error(`mirror preparation contains factories the current review bounds cannot verify; no factories were run:\n${prepared.review.unreviewable.map(item => `${item.entry}: ${item.reason}`).join('\n').slice(0, 4096)}`);
  const setup = prepared.setup;
  const agentDir = prepared.agentDir;
  const themePath = resolveThemeFile(setup.themesPaths, setup.defaultTheme, setup.diagnostics);
  // Native TOML palettes are resolved by the host; JSON helpers also see the
  // chosen Pi palette during review, before any factory/helper is imported.
  const piTheme = themePath?.endsWith('.json') ? { name: readPiTheme(themePath).name, path: themePath } : undefined;
  const options = { cwd, env: { ...env, OCTET_PI_AGENT_DIR: agentDir }, piAgentDir: agentDir, piTheme, activeNativeTools };
  const cached = cache ? mirrorCache(prepared, { env: options.env, activeNativeTools, strict, providerCredentials }) : undefined;
  let reused = cached?.read();
  // Pi runs every factory at every start (pi-coding-agent 1.10.0
  // dist/core/extensions/loader.js:622), so one that failed over a missing file
  // or service works once that is there. Try only the ones that failed: a
  // feature octet does not support is decided by the sources in the cache key.
  const failed = reused?.routed.filter(item => !item.route && !/^unsupported_feature /.test(String(item.error))) ?? [];
  if (failed.length) {
    const retried = new Map((await routeExtensions(failed.map(item => item.entry), { ...options, expectedSourceHashes: prepared.sourceHashes })).map(item => [item.entry, item]));
    reused = [...retried.values()].some(item => item.route) ? undefined
      : { ...reused, routed: reused.routed.map(item => retried.get(item.entry) ?? item) };
  }
  // Capture and runtime share one persistent cache outside the watched bundle.
  // Cache writes are not executable edits and must not trigger live reload.
  const captureCacheDir = mirrorCacheDirectory(env);
  const combined = reused || !cache || activeNativeTools.size ? undefined : await captureCombined(setup.extensions, { ...options, cacheDir: captureCacheDir,
    nativeSources: Object.fromEntries(Object.entries(prepared.sourceHashes).map(([entry, hashes]) => [realpathSync(entry), hashes])),
    warmFiles: Object.entries(prepared.sourceHashes).flatMap(([entry, hashes]) =>
      // Plain-ESM closures load natively (lib/native-esm.mjs); only the rest needs babel.
      nativeEsmAvailable() && !nativeIneligibleReason(realpathSync(entry), hashes) && !nativeLikelyDeclines(hashes, { ...typeboxAliases(), ...emulatedPiAliases() }) ? [] : Object.keys(hashes)) });
  let routed = reused?.routed;
  if (!routed && combined) {
    // Only what the combined capture skipped is probed on its own, for the
    // installed-Pi route; a factory that ran out of time is not tried twice.
    const retry = setup.extensions.filter(entry => combined.skipped.has(entry)
      && combined.routes[realpathSync(entry)] === 'shims' && !/^setup did not finish within /.test(combined.skipped.get(entry)));
    const probed = new Map((retry.length ? await routeExtensions(retry, { ...options, expectedSourceHashes: prepared.sourceHashes,
      capturedShimFailures: combined.singleFailure ? combined.skipped : undefined }) : []).map(result => [result.entry, result]));
    routed = setup.extensions.map(entry => probed.get(entry)
      ?? (combined.skipped.has(entry) ? { entry, route: null, error: combined.skipped.get(entry) } : { entry, route: combined.routes[realpathSync(entry)] }));
  }
  routed ??= await routeExtensions(setup.extensions, { ...options, expectedSourceHashes: prepared.sourceHashes });
  const refused = routed.filter(result => !result.route);
  // A factory octet cannot run (for example one that needs a terminal it does
  // not own) is left out and listed, so one unsupported extension never blocks
  // the rest of the setup, even when it is the only one: its prompts, skills
  // and themes still load. A registration collision always needs an owner
  // decision, never exclusion; --strict refuses every unsupported factory too.
  if (refused.length && (strict || refused.some(result => result.disposition === 'review_required'))) {
    throw new Error(`mirror review refused factories (no partial import):\n${refused.map(result => `${result.entry}: ${result.error}`).join('\n').slice(0, 4096)}${strict ? '\nRerun without --strict to mirror the rest of your Pi setup without these factories.' : ''}`);
  }
  const mirrorExcluded = refused.map(result => ({ entry: realpathSync(result.entry), reason: String(result.error).slice(0, 512) }));
  const accepted = routed.filter(result => result.route);
  const current = reused ? prepared : mirrorPreparation({ output, cwd, env, projectTrusted });
  if (current.review.fingerprint !== prepared.review.fingerprint) throw new Error('Pi setup changed during mirror review; prepare and review again before capture');
  const expectedSourceHashes = Object.fromEntries(Object.entries(prepared.sourceHashes).map(([entry, hashes]) => [realpathSync(entry), hashes]));
  const result = configure({ output, reviewed, overwrite, providerCredentials, ...options, mirrorPiSetup: true,
    expectedSourceHashes, piSetupFingerprint: prepared.review.fingerprint, mirrorExcluded,
    extensions: accepted.map(result => result.entry), routes: Object.fromEntries(accepted.map(result => [result.entry, result.route])),
    capturedRegistrations: reused?.registrations ?? (combined && !combined.skipped.size ? combined.registrations : undefined), captureCacheDir });
  phase('configure.done');
  const { config } = result;
  // Timeouts, missing dependencies and unavailable installed-Pi graphs can
  // recover without changing factory sources or the managed Pi version. Never
  // pin those exclusions in the catalog cache; the next start must retry them.
  const transientRefusal = refused.some(item => /^(setup did not finish within |installed_pi_unavailable\b)|\b(Cannot find module|Cannot find package|ERR_MODULE_NOT_FOUND)\b/.test(String(item.error)));
  if (cached && !reused && !transientRefusal) cached.write({ routed, registrations: result.capturedRegistrations });
  if (reused) log('  Reused the captured catalog: the Pi setup and its factories are unchanged');
  for (const message of setup.diagnostics.slice(0, 32)) log(`  ${message}`);
  for (const skipped of setup.unsupportedPackages) log(`  ${skipped.line}`);
  for (const item of mirrorExcluded) log(`  excluded      ${label(item.entry)}: ${item.reason.slice(0, 160)}`);
  log(`  Mirrored Pi setup at ${agentDir}: ${setup.extensions.length} extensions, ${setup.skillsPaths.length} skill paths, ${setup.promptsPaths.length} prompt paths, ${setup.themesPaths.length} theme paths`);
  log(`  Selected palette: ${setup.defaultTheme ?? 'none'}; keybindings: ${setup.keybindingsPath ? 'yes' : 'no'}; model: ${setup.defaultModel ? `${setup.defaultModel.provider}/${setup.defaultModel.model}` : 'none'}`);
  return { ...result, setup, config, routed };
}
// The user's enabled Pi extensions, resolved by the installed Pi's own
// package manager exactly as Pi would load them. Read-only: settings are
// never written and missing packages are skipped, never installed.
async function piResources({ cwd = process.cwd(), env = process.env } = {}) {
  const install = locateInstalledPi(env);
  const pi = await import(pathToFileURL(install.packages['coding-agent'].entry).href);
  const settingsManager = pi.SettingsManager.create(cwd, install.agentDir);
  const resolved = await new pi.DefaultPackageManager({ cwd, agentDir: install.agentDir, settingsManager }).resolve(async () => 'skip');
  return { install, resolved, settingsManager };
}
const enabledPaths = resources => resources.filter(r => r.enabled && !r.path.startsWith('builtin:')).map(r => r.path);
export async function piExtensions(options = {}) {
  return enabledPaths((await piResources(options)).resolved.extensions);
}

const builtinTools = new Set(BUILTIN_TOOL_NAMES);
// Known first-party manifest names; presence alone never decides ownership.
// test/import.test.mjs pins this list to ../release-catalog.txt.
export const FIRST_PARTY_EXTENSIONS = Object.freeze(['octet-codemode', 'octet-computer-use', 'octet-mcp', 'octet-subagents', 'octet-web-search']);
// Installed first-party extensions live next to this adapter (bundles, source
// checkouts) or in the user's octet extension directory.
// Maps each tool an installed first-party extension declares to its owner.
// Reads at most one bounded manifest per first-party name and root.
export function firstPartyTools(roots) {
  const owners = new Map();
  for (const dir of roots) for (const name of FIRST_PARTY_EXTENSIONS) {
    let source;
    try { source = readFileSync(join(dir, name, 'extension.toml'), 'utf8'); } catch { continue; }
    if (source.length > 1048576) continue;
    const section = source.split(/^\[contributes\]\s*$/m)[1]?.split(/^\[/m)[0] ?? '';
    const tools = section.match(/^tools\s*=\s*\[([^\]]*)\]/m)?.[1] ?? '';
    for (const [, tool] of tools.matchAll(/"([^"]+)"/g)) if (!owners.has(tool)) owners.set(tool, name);
  }
  return owners;
}
async function probe(entry, route, { cwd, env, owners = new Map(), piAgentDir, piTheme }) {
  const dir = piTheme || piAgentDir ? mkdtempSync(join(tmpdir(), 'octet-pi-probe-')) : undefined;
  try {
    const args = [join(root, 'runner.mjs'), '--pi-runtime', route, '--inspect',
      ...(dir ? ['--config', captureConfig(dir, [entry], {}, { piAgentDir, piTheme })] : [entry])];
    return await new Promise(done => {
      const child = spawn(process.execPath, args, { cwd, env, stdio: ['ignore', 'pipe', 'pipe'] });
      let stderr = '', stdout = '', overflow = false;
      const timer = setTimeout(() => child.kill('SIGKILL'), 30000);
      child.stdout.on('data', chunk => {
        if (overflow) return;
        stdout += chunk;
        if (Buffer.byteLength(stdout) > 4194304) { overflow = true; child.kill('SIGKILL'); }
      });
      child.stderr.on('data', chunk => { stderr = (stderr + chunk).slice(-65536); });
      child.on('error', error => { clearTimeout(timer); done({ ok: false, error: error.message }); });
      child.on('close', code => {
        clearTimeout(timer);
        if (code !== 0 || overflow) return done({ ok: false, error: overflow ? 'registration output exceeds limit' : stderr.trim().split('\n')[0]?.replace(/^\[pi-compat startup\] /, '') || `exit ${code}` });
        try {
          const metadata = JSON.parse(stdout).result;
          const owned = metadata.tools.filter(tool => owners.has(tool.name)).map(tool => `${tool.name} is owned by the active native extension ${owners.get(tool.name)}`);
          done(owned.length ? { ok: false, conflict: true, error: `active native tool collision: ${owned.join('; ')}; choose one owner and review again (the factory's unrelated registrations were not discarded)` } : { ok: true });
        } catch (error) { done({ ok: false, error: `invalid registration output: ${error.message}` }); }
      });
    });
  } finally { if (dir) rmSync(dir, { recursive: true, force: true }); }
}

// Chooses each extension's route: octet's emulated path when it loads there,
// otherwise the installed Pi; an extension that loads on neither is skipped.
export async function routeExtensions(extensions, { installed = true, concurrency = 6, cwd = process.cwd(), env = process.env, piAgentDir, piTheme, activeNativeTools = new Map(), expectedSourceHashes, capturedShimFailures } = {}) {
  if (!Array.isArray(extensions) || extensions.length > 64) throw new Error('Supply at most 64 entrypoints');
  if (!Number.isInteger(concurrency) || concurrency < 1 || concurrency > 64) throw new Error('concurrency must be 1..64');
  // Only an authoritative selected/active owner catalog can establish a
  // collision. An installed manifest, even first-party, is not activation.
  if (!(activeNativeTools instanceof Map)) throw new Error('activeNativeTools must be a selected native tool-owner Map');
  const results = new Array(extensions.length), owners = activeNativeTools;
  let next = 0;
  const worker = async () => {
    while (next < extensions.length) {
      const index = next++, entry = extensions[index];
      if (expectedSourceHashes && !isDeepStrictEqual(expectedSourceHashes[entry], reviewedSourceHashes(entry))) {
        results[index] = { entry, route: null, error: 'factory sources changed since mirror preparation; prepare and review again' };
        continue;
      }
      const emulated = capturedShimFailures?.has(entry) ? { ok: false, error: capturedShimFailures.get(entry) }
        : await probe(entry, 'shims', { cwd, env, owners, piAgentDir, piTheme });
      if (emulated.ok) { results[index] = { entry, route: 'shims' }; continue; }
      // A setup that ran out of time is not a missing Pi helper; the installed
      // route would only stall again and double the wait.
      const outOfTime = /^setup did not finish within /.test(emulated.error ?? '');
      const viaPi = installed && !emulated.conflict && !outOfTime ? await probe(entry, 'installed', { cwd, env, owners, piAgentDir, piTheme }) : emulated;
      // Without a managed Pi the fallback says only that; the emulated
      // failure explains the factory, unless it only asked for that fallback.
      const failed = !viaPi.ok && /^installed_pi_unavailable\b/.test(viaPi.error ?? '')
        && !/^pi_compat_fallback_eligible\b/.test(emulated.error ?? '') ? emulated : viaPi;
      results[index] = viaPi.ok ? { entry, route: 'installed' } : { entry, route: null, error: failed.error, ...(failed.conflict ? { disposition: 'review_required' } : {}) };
    }
  };
  await Promise.all(Array.from({ length: Math.min(concurrency, extensions.length) }, worker));
  return results;
}

const label = entry => {
  const parts = entry.split(sep), at = parts.lastIndexOf('node_modules');
  if (at < 0) return entry;
  const name = parts[at + 1]?.startsWith('@') ? parts.slice(at + 1, at + 3).join('/') : parts[at + 1];
  const rest = parts.slice(at + (name.startsWith('@') ? 3 : 2)).join('/');
  return `${name} ${rest}`;
};

// One step from an installed Pi 1.0.2 setup to a configured bridge.
export async function configureFromPi({ output, reviewed, expectedFingerprint, overwrite = false, providerCredentials = false, cwd = process.cwd(), env = process.env, log = console.log, mirror = false, projectTrusted = false, activeNativeTools = new Map(), strict = false }) {
  if (mirror) return configureMirror({ output, reviewed, expectedFingerprint, overwrite, providerCredentials, cwd, env, log, projectTrusted, activeNativeTools, strict });
  if (!reviewed) throw new Error('Loading your Pi extensions runs their code with your permissions, as in Pi; pass --reviewed to accept');
  output = resolve(output);
  if (basename(output) !== 'octet-pi-compat') throw new Error('--output direct-child directory must be named octet-pi-compat');
  for (const name of ['extension.toml', 'bridge.json']) if (!overwrite && existsSync(join(output, name))) throw new Error(`${name} exists; use --overwrite after reviewing the changed catalog`);
  checkThemeImportOutput(output, overwrite);
  const { install, resolved, settingsManager } = await piResources({ cwd, env });
  const piAgentDir = install.agentDir;
  const extensions = [...new Set(enabledPaths(resolved.extensions).map(entry => realpathSync(entry)))];
  if (!extensions.length) throw new Error(`no enabled extensions in your Pi ${install.version} setup`);
  const themeImport = planThemeImport({ output, paths: enabledPaths(resolved.themes), selection: settingsManager.getThemeSetting(),
    thinkingLevel: settingsManager.getDefaultThinkingLevel(), builtinDir: join(install.packages['coding-agent'].dir, 'dist/modes/interactive/theme') });
  checkThemeImportOutput(output, overwrite, themeImport.themes);
  const options = { cwd, env: { ...env, OCTET_PI_AGENT_DIR: piAgentDir }, piAgentDir, piTheme: themeImport.selected, activeNativeTools };
  const routed = await routeExtensions(extensions, options);
  const collisions = routed.filter(result => result.disposition === 'review_required');
  if (collisions.length) throw new Error(collisions.map(result => `${result.entry}: ${result.error}`).join('\n'));
  let accepted = routed.filter(r => r.route);
  // Ordinary failures can be isolated, but an active registration collision
  // needs an explicit owner choice, not loss of the factory's other commands.
  while (accepted.length) {
    const routes = Object.fromEntries(accepted.map(r => [r.entry, r.route]));
    const captured = capture(accepted.map(r => r.entry), routes, options);
    const skippedLines = captured.stderr.split('\n').filter(line => line.startsWith('[pi-compat] skipped '));
    if (skippedLines.some(line => line.includes('duplicate registration'))) throw new Error(`active registration collision; choose one owner and review again (no partial import):\n${skippedLines.join('\n').slice(0, 4096)}`);
    if (captured.status === 0 && !skippedLines.length) break;
    const skipped = new Set(skippedLines.map(line => line.slice('[pi-compat] skipped '.length).split(': ')[0]));
    for (const r of accepted) if (skipped.has(realpathSync(r.entry))) { r.route = null; r.error = skippedLines.find(l => l.includes(r.entry))?.split(': ').slice(1).join(': ') ?? 'skipped'; }
    if (!skipped.size) throw new Error(`registration capture failed: ${captured.stderr.slice(-4096)}`);
    accepted = accepted.filter(r => r.route);
  }
  if (!accepted.length) throw new Error('none of your Pi extensions loaded');
  const result = configure({ output, reviewed, overwrite, providerCredentials, ...options, extensions: accepted.map(r => r.entry),
    piTheme: themeImport.selected, themePaths: themeImport.themes.map(theme => theme.nativePath),
    routes: Object.fromEntries(accepted.map(r => [r.entry, r.route])) });
  writeThemeImport(themeImport, { overwrite });
  for (const r of routed) log(r.route === 'shims' ? `  octet         ${label(r.entry)}` : r.route === 'installed' ? `  via Pi ${install.version}  ${label(r.entry)}` : `  skipped       ${label(r.entry)}: ${String(r.error).slice(0, 160)}`);
  for (const message of themeImport.diagnostics) log(`  ${message}`);
  log(`  Imported ${themeImport.themes.length} Pi themes; the enabled bridge contributes them and its startup preference. Host settings were not changed.`);
  if (themeImport.launchArgs.length) log(`  Optional standalone theme options (not needed with the bridge): ${themeImportLaunchHint(themeImport)}`);
  return { ...result, routed, themeImport };
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    const args = process.argv.slice(2), extensions = []; let output, reviewed = false, overwrite = false, providerCredentials = false, fromPi = false, mirror = false, prepareMirror = false, json = false, projectTrusted = false, strict = false, skipUnsupported = false, expectedFingerprint;
    for (let i = 0; i < args.length; i++) {
      if (args[i] === '--output') output = args[++i];
      else if (args[i] === '--reviewed') reviewed = true;
      else if (args[i] === '--overwrite') overwrite = true;
      else if (args[i] === '--provider-credentials') providerCredentials = true;
      else if (args[i] === '--from-pi') fromPi = true;
      else if (args[i] === '--mirror') mirror = true;
      else if (args[i] === '--prepare-mirror') prepareMirror = true;
      else if (args[i] === '--json') json = true;
      else if (args[i] === '--project-trusted') projectTrusted = true;
      else if (args[i] === '--strict') strict = true;
      // Accepted for older instructions: excluding unsupported factories is now the default.
      else if (args[i] === '--skip-unsupported') skipUnsupported = true;
      else if (args[i] === '--expected-fingerprint') expectedFingerprint = args[++i];
      else if (args[i].startsWith('-')) throw new Error(`unknown configure option ${args[i]}`);
      else extensions.push(args[i]);
    }
    if (!output) throw new Error('Usage: node configure.mjs --prepare-mirror --output /absolute/extensions/octet-pi-compat --json [--project-trusted] | node configure.mjs --reviewed --from-pi --mirror --output ... --expected-fingerprint <sha256> [--project-trusted]');
    if (prepareMirror) {
      if (!json || reviewed || fromPi || mirror || overwrite || providerCredentials || expectedFingerprint || extensions.length) throw new Error('--prepare-mirror is read-only and requires --json; use only --output and optional --project-trusted');
      console.log(JSON.stringify(preparePiMirror({ output, projectTrusted })));
    } else {
      if (json) throw new Error('--json is only valid with --prepare-mirror');
      if (fromPi && extensions.length) throw new Error('--from-pi reads your Pi setup; do not also list entrypoints');
      if (mirror && !fromPi) throw new Error('--mirror reads your Pi setup; it requires --from-pi');
      if ((skipUnsupported || strict) && !mirror) throw new Error('--strict and --skip-unsupported are only valid with --mirror');
      if (skipUnsupported && strict) throw new Error('--strict and --skip-unsupported contradict each other');
      if (mirror && !expectedFingerprint) throw new Error(mirrorReviewPrompt(preparePiMirror({ output, projectTrusted }), { strict }));
      if (expectedFingerprint && !mirror) throw new Error('--expected-fingerprint requires --mirror');
      const result = fromPi ? await configureFromPi({ output, reviewed, expectedFingerprint, overwrite, providerCredentials, mirror, projectTrusted, strict }) : configure({ output, extensions, reviewed, overwrite, providerCredentials });
      if (mirror) console.log(`Mirrored your Pi setup into ${result.output}. Not enabled or trusted. Dependencies remain in ${root}.`);
      else console.log(`Configured ${result.registrations.commands.length} commands, ${result.registrations.tools.length} tools in ${result.output}. Not enabled or trusted. Dependencies remain in ${root}.`);
    }
  } catch (error) { console.error(error.message); process.exitCode = 1; }
}
