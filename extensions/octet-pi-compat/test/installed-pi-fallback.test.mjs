// Opt-in installed-Pi fallback (path B). Fixture installs are generated in a
// temporary directory (node_modules/ is gitignored) and selected with
// OCTET_PI_AGENT_DIR; a few tests exercise the user's real managed Pi.
import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { createInterface } from 'node:readline';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { homedir, tmpdir } from 'node:os';
import { join } from 'node:path';
import { root, inspect, host } from './helper.mjs';
import { PI_SUPPORTED_RANGE, piReleaseSupported } from '../lib/pi-modules.mjs';
import { PI_MANIFEST_VERSIONS } from '../lib/pi-manifests.mjs';

const fixture = name => join(root, 'test/fixtures/installed-pi', name);
const runner = join(root, 'runner.mjs');
const piVersion = readFileSync(join(root, 'lib/public-helpers.mjs'), 'utf8').match(/export const VERSION = '([^']+)'/)[1];

function run(extensions, { mode, env = {} } = {}) {
  const result = spawnSync(process.execPath, [runner, ...(mode ? ['--pi-runtime', mode] : []), '--inspect', ...extensions],
    // Real Pi 1.5.0 loads a much larger native ESM graph than 1.0.2; the fake
    // installs are fast, the managed-release cases are not.
    { encoding: 'utf8', timeout: 60000, maxBuffer: 1048576, env: { ...process.env, ...env } });
  const fallback = result.stderr.split('\n').find(line => line.startsWith('[pi-compat fallback] '));
  return { ...result, metadata: result.status === 0 ? JSON.parse(result.stdout).result : undefined,
    fallback: fallback && JSON.parse(fallback.slice('[pi-compat fallback] '.length)) };
}
const describe = (metadata, name) => metadata.commands.find(c => c.name === name)?.description;

// Fake managed install: <agent>/install/current-version + releases/<v>/node_modules/@earendil-works/*.
function fakeInstall(t, { version = '1.0.2', packageVersion = version, omit } = {}) {
  const agent = mkdtempSync(join(tmpdir(), 'octet-installed-pi-'));
  t.after(() => rmSync(agent, { recursive: true, force: true }));
  mkdirSync(join(agent, 'install'), { recursive: true });
  writeFileSync(join(agent, 'install', 'current-version'), `${version}\n`);
  const modules = {
    'pi-coding-agent': `export const formatReadLineRange = text => ({ fixture: text });
export const VERSION = 'real-fixture';
export class ProjectTrustStore { constructor() { throw new Error('real ProjectTrustStore must never run'); } }
export const fixtureOnlyHelper = () => 'real unclassified helper ran';`,
    'pi-ai': `export const createProvider = () => { throw new Error('real createProvider must never run'); };`,
    'pi-tui': `export const visibleWidth = () => -1;`,
    'pi-agent-core': `export class Agent {}`,
  };
  // Pi 1.0.2 resolves pi-ai's root to its compat entry, plus oauth and the
  // provider registry through a subpath pattern.
  const extraExports = { 'pi-ai': { './compat': 'compat.js', './oauth': 'oauth.js', './providers/*': 'providers/*.js' } };
  for (const [name, source] of Object.entries(modules)) {
    if (name === omit) continue;
    const dir = join(agent, 'install', 'releases', version, 'node_modules', '@earendil-works', name);
    mkdirSync(join(dir, 'dist'), { recursive: true });
    const exports = { '.': { import: './dist/index.js' } };
    for (const [key, file] of Object.entries(extraExports[name] ?? {})) exports[key] = { import: `./dist/${file}` };
    writeFileSync(join(dir, 'package.json'), JSON.stringify({ name: `@earendil-works/${name}`, version: packageVersion, type: 'module', exports }));
    writeFileSync(join(dir, 'dist', 'index.js'), source + '\n');
    if (name === 'pi-ai') {
      mkdirSync(join(dir, 'dist', 'providers'), { recursive: true });
      writeFileSync(join(dir, 'dist', 'compat.js'), source + '\n');
      writeFileSync(join(dir, 'dist', 'oauth.js'), 'export {};\n');
      writeFileSync(join(dir, 'dist', 'providers', 'all.js'), 'export {};\n');
      writeFileSync(join(dir, 'dist', 'models-store.js'), 'export class InMemoryModelsStore {}\n');
    }
  }
  return { OCTET_PI_AGENT_DIR: agent };
}

test('path A reports a structured fallback-eligible error for a Pi export the shims lack', () => {
  const entry = fixture('missing-export.ts');
  const result = run([entry]);
  assert.equal(result.status, 1);
  assert.match(result.stderr, /^\[pi-compat startup\] pi_compat_fallback_eligible .*octet shims lack or refuse @earendil-works\/pi-coding-agent\.formatReadLineRange/m);
  assert.equal(result.fallback.fallback_eligible, true);
  assert.equal(result.fallback.entrypoint, entry);
  assert.equal(result.fallback.entrypoint_sha256, createHash('sha256').update(readFileSync(entry)).digest('hex'));
  assert.deepEqual(result.fallback.missing_exports, [{ specifier: '@earendil-works/pi-coding-agent', name: 'formatReadLineRange', file: entry }]);
  assert.match(result.fallback.original_error, /formatReadLineRange\) is not a function/);
  assert.equal(result.fallback.supported_installed_pi, PI_SUPPORTED_RANGE);
});

test('path A classifies a gap in a relative helper module, including legacy package names', () => {
  const result = run([fixture('helper-gap.ts')]);
  assert.equal(result.status, 1);
  assert.deepEqual(result.fallback.missing_exports.map(g => [g.specifier, g.name, g.file]),
    [['@mariozechner/pi-coding-agent', 'formatReadLineRange', fixture('helper-gap-lib.ts')]]);
});

test('path A failures unrelated to Pi exports keep their original error and no fallback data', () => {
  const result = run([fixture('broken.ts')]);
  assert.equal(result.status, 1);
  assert.equal(result.stderr.trim(), `[pi-compat startup] factory module failed on purpose ${piVersion.length}`);
  assert.equal(result.fallback, undefined);
});

test('mode not selected: path A output is identical to explicit shims mode and never touches the Pi install', t => {
  const env = fakeInstall(t, { version: '9.9.9' }); // would fail loudly if path B were consulted
  const core = join(root, 'test/fixtures/core.ts');
  const implicit = run([core], { env }), explicit = run([core], { mode: 'shims', env });
  assert.equal(implicit.status, 0, implicit.stderr);
  assert.equal(implicit.stdout, explicit.stdout);
  assert.equal(implicit.stderr, explicit.stderr);
  assert.deepEqual(implicit.metadata, inspect([core]));
  const config = join(mkdtempSync(join(tmpdir(), 'octet-bridge-')), 'bridge.json');
  t.after(() => rmSync(join(config, '..'), { recursive: true, force: true }));
  writeFileSync(config, JSON.stringify({ extensions: [core] }));
  const fromConfig = spawnSync(process.execPath, [runner, '--config', config, '--inspect'], { encoding: 'utf8', timeout: 20000, env: { ...process.env, ...env } });
  assert.equal(fromConfig.stdout, implicit.stdout);
});

test('installed mode loads the gap from installed Pi while shim exports keep winning', t => {
  const env = fakeInstall(t);
  const result = run([fixture('missing-export.ts')], { mode: 'installed', env });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(describe(result.metadata, 'installed-probe'), `parsed={"fixture":"plain text"} version=${piVersion}`);
  const legacy = run([fixture('helper-gap.ts')], { mode: 'installed', env });
  assert.equal(legacy.status, 0, legacy.stderr);
  assert.equal(describe(legacy.metadata, 'helper'), 'object');
});

test('installed mode awaits the native ESM package graph before exposing synchronous overlays', t => {
  const env = fakeInstall(t);
  const dir = join(env.OCTET_PI_AGENT_DIR, 'install/releases/1.0.2/node_modules/@earendil-works/pi-coding-agent/dist');
  // A pending native import cannot be read through require(), even when the
  // overlay itself is CommonJS. Keep the dependency asynchronous so this
  // regression is independent of filesystem speed or Node's module cache.
  writeFileSync(join(dir, 'pending.mjs'), 'await new Promise(resolve => setTimeout(resolve, 20));\n');
  writeFileSync(join(dir, 'index.js'), `import './pending.mjs';\n${readFileSync(join(dir, 'index.js'), 'utf8')}`);
  const result = run([fixture('missing-export.ts')], { mode: 'installed', env });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(describe(result.metadata, 'installed-probe'), `parsed={"fixture":"plain text"} version=${piVersion}`);
});

test('installed overlays preserve subclassable shim and admitted native constructors', t => {
  const env = fakeInstall(t);
  const tui = join(env.OCTET_PI_AGENT_DIR, 'install/releases/1.0.2/node_modules/@earendil-works/pi-tui/dist/index.js');
  writeFileSync(tui, `${readFileSync(tui, 'utf8')}\nexport class HStack { render() { return 'native-stack'; } }\n`);
  const dir = mkdtempSync(join(tmpdir(), 'octet-installed-subclass-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const entry = join(dir, 'subclass.ts');
  writeFileSync(entry, `import { Container, HStack, StdinBuffer } from '@earendil-works/pi-tui';
import { CustomEditor, ExtensionRunner } from '@earendil-works/pi-coding-agent';
import { InMemoryModelsStore } from '@earendil-works/pi-ai';
class ChildModels extends InMemoryModelsStore {}
class ChildInput extends StdinBuffer {}
class RefusedRunner extends ExtensionRunner {}
try { new RefusedRunner(); throw Error('runner was not refused'); } catch (error) { if (!/unsupported_feature/.test(String(error))) throw error; }
class ChildContainer extends Container {}
class ChildStack extends HStack {}
class ChildEditor extends CustomEditor {}
export default pi => pi.registerCommand('subclass-probe', {
  description: [new ChildContainer() instanceof Container, new ChildStack() instanceof HStack, Object.getPrototypeOf(ChildEditor.prototype) === CustomEditor.prototype, new ChildModels() instanceof InMemoryModelsStore, Object.getPrototypeOf(ChildInput.prototype) === StdinBuffer.prototype].join(' '),
  handler() {}
});`);
  const result = run([entry], { mode: 'installed', env });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(describe(result.metadata, 'subclass-probe'), 'true true true true true');
});

test('installed mode via bridge.json pi_runtime field', t => {
  const env = fakeInstall(t);
  const dir = mkdtempSync(join(tmpdir(), 'octet-bridge-')); t.after(() => rmSync(dir, { recursive: true, force: true }));
  writeFileSync(join(dir, 'bridge.json'), JSON.stringify({ extensions: [fixture('missing-export.ts')], pi_runtime: 'installed' }));
  const result = spawnSync(process.execPath, [runner, '--config', join(dir, 'bridge.json'), '--inspect'], { encoding: 'utf8', timeout: 20000, env: { ...process.env, ...env } });
  assert.equal(result.status, 0, result.stderr);
  assert.match(JSON.parse(result.stdout).result.commands[0].description, /^parsed=\{"fixture":"plain text"\}/);
});

test('installed mode refuses real Pi names that would take over octet-owned side effects', t => {
  const env = fakeInstall(t);
  const result = run([fixture('denied.ts')], { mode: 'installed', env });
  assert.equal(result.status, 0, result.stderr);
  assert.match(describe(result.metadata, 'trust'), /^unsupported_feature pi-coding-agent\.ProjectTrustStore: operation is not available through this host-owned shim$/);
  assert.match(describe(result.metadata, 'provider'), /^unsupported_feature pi-ai\.createProvider: operation is not available through this host-owned shim$/);
  const unclassified = run([fixture('unclassified.ts')], { mode: 'installed', env });
  assert.equal(unclassified.status, 0, unclassified.stderr);
  assert.match(describe(unclassified.metadata, 'unclassified'), /^unsupported_feature pi-coding-agent\.fixtureOnlyHelper: not classified for the installed-Pi fallback/);
});

test('installed mode fails loudly for a missing, unsupported, or inconsistent Pi install', t => {
  const entry = [fixture('missing-export.ts')];
  const cases = [
    [{ OCTET_PI_AGENT_DIR: join(tmpdir(), 'octet-no-such-pi-agent') }, /could not read managed Pi version from .*current-version \(ENOENT\)/],
    [fakeInstall(t, { version: '1.0.1' }), /installed Pi 1\.0\.1 is outside the supported range/],
    [fakeInstall(t, { version: '1.4.0-beta.1' }), /installed Pi 1\.4\.0-beta\.1 is outside the supported range/],
    [fakeInstall(t, { version: '2.0.0' }), /installed Pi 2\.0\.0 is outside the supported range/],
    [fakeInstall(t, { version: '0.99.2' }), /installed Pi 0\.99\.2 is outside the supported range/],
    [fakeInstall(t, { packageVersion: '1.0.1' }), /reports @earendil-works\/pi-coding-agent@1\.0\.1, expected 1\.0\.2/],
    [fakeInstall(t, { omit: 'pi-tui' }), /@earendil-works\/pi-tui is missing or unreadable in Pi 1\.0\.2/],
    [fakeInstall(t, { omit: 'pi-agent-core' }), /@earendil-works\/pi-agent-core is missing or unreadable in Pi 1\.0\.2/],
  ];
  for (const [env, message] of cases) {
    const result = run(entry, { mode: 'installed', env });
    assert.equal(result.status, 1);
    assert.match(result.stderr, /^\[pi-compat startup\] installed_pi_unavailable /);
    assert.match(result.stderr, message);
    assert.match(result.stderr, /no silent fallback/);
    assert.equal(result.stdout, '');
  }
  const invalid = run(entry, { mode: 'vendored' });
  assert.equal(invalid.status, 1);
  assert.match(invalid.stderr, /pi_runtime must be "shims" or "installed"/);
});

test('installed mode accepts every release a manifest governs, and diagnoses a substituted one', t => {
  for (const version of ['1.0.2', '1.1.0', '1.4.0', '1.4.9', '1.5.0', '1.5.2', '1.6.0']) {
    const result = run([fixture('denied.ts')], { mode: 'installed', env: fakeInstall(t, { version }) });
    assert.equal(result.status, 0, `${version}: ${result.stderr}`);
    assert.match(describe(result.metadata, 'trust'), /^unsupported_feature pi-coding-agent\.ProjectTrustStore/);
  }
  assert.equal(piReleaseSupported('1.4.0'), true);
  assert.equal(piReleaseSupported('1.0.2'), true);
  assert.equal(piReleaseSupported('1.5.0'), true);
  // Reviewed releases, with their own manifest or sharing one, load without a note.
  for (const version of ['1.9.1', '1.12.0']) {
    const reviewed = run([fixture('denied.ts')], { mode: 'installed', env: fakeInstall(t, { version }) });
    assert.equal(reviewed.status, 0, `${version}: ${reviewed.stderr}`);
    assert.doesNotMatch(reviewed.stderr, /unverified/, version);
  }
  // A release newer than the highest manifest reuses it, and says so on stderr.
  const untested = run([fixture('denied.ts')], { mode: 'installed', env: fakeInstall(t, { version: '1.12.1' }) });
  assert.equal(untested.status, 0, untested.stderr);
  assert.match(untested.stderr, /\[pi-compat manifest\] installed Pi 1\.12\.1 has no manifest; using 1\.12\.0 routes and classifications unverified/);
  for (const version of ['1.0.1', '1.4.0-rc.1', '01.4.0', '1.4', '', '2.0.0']) assert.equal(piReleaseSupported(version), false, version);
  assert.deepEqual(PI_MANIFEST_VERSIONS, ['1.0.2', '1.5.0', '1.5.2', '1.6.0', '1.12.0']);
  assert.equal(PI_SUPPORTED_RANGE, '>=1.0.2 <2.0.0');
});

test('host initialize receives the fallback data on the JSON-RPC error', async t => {
  const entry = fixture('missing-export.ts');
  const child = spawn(process.execPath, [runner, entry], { stdio: ['pipe', 'pipe', 'pipe'] });
  t.after(() => child.kill());
  const frame = new Promise(resolve => createInterface({ input: child.stdout }).on('line', line => resolve(JSON.parse(line))));
  child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'initialize', params: { api_version: '0.4', workspace: root, host,
    contributes: {}, protocol: { version: '0.4', required_features: ['request_cancellation', 'content_parts'], optional_features: [], limits: { max_concurrent_requests: 8 } } } }) + '\n');
  const reply = await frame;
  assert.equal(reply.id, 1);
  assert.equal(reply.error.code, -32030);
  assert.match(reply.error.message, /^pi_compat_fallback_eligible /);
  assert.equal(reply.error.data.fallback_eligible, true);
  assert.deepEqual(reply.error.data.missing_exports.map(g => g.name), ['formatReadLineRange']);
});

const realVersionFile = join(homedir(), '.pi', 'agent', 'install', 'current-version');
const realVersion = existsSync(realVersionFile) ? readFileSync(realVersionFile, 'utf8').split('\n', 1)[0] : '';
test('installed mode against the real managed Pi install', { skip: piReleaseSupported(realVersion) ? false : `no supported managed Pi at ${realVersionFile}` }, () => {
  const env = { OCTET_PI_AGENT_DIR: '' }; // default resolution: ~/.pi/agent
  const result = run([fixture('parse-skill-existing.ts')], { mode: 'installed', env });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(describe(result.metadata, 'installed-probe'), `parsed=null version=${piVersion}`);
  const denied = run([fixture('denied.ts')], { mode: 'installed', env });
  assert.equal(denied.status, 0, denied.stderr);
  assert.match(describe(denied.metadata, 'trust'), /^unsupported_feature pi-coding-agent\.ProjectTrustStore/);
  assert.match(describe(denied.metadata, 'provider'), /^unsupported_feature pi-ai\.createProvider/);
});

test('both routes expose brokered builtin definitions instead of raw installed execution', { skip: piReleaseSupported(realVersion) ? false : `no supported managed Pi at ${realVersionFile}` }, () => {
  const env = { OCTET_PI_AGENT_DIR: '' };
  const pathA = run([fixture('builtin-tools.ts')], { env });
  assert.equal(pathA.status, 0, pathA.stderr);
  assert.equal(describe(pathA.metadata, 'builtin-tools'), 'bash=bash:function read=read:function');
  const installed = run([fixture('builtin-tools.ts')], { mode: 'installed', env });
  assert.equal(installed.status, 0, installed.stderr);
  assert.equal(describe(installed.metadata, 'builtin-tools'), 'bash=bash:function read=read:function');
});

test('path A constructs a shell definition without requesting installed authority', () => {
  const pathA = run([fixture('shimmed-builtin.ts')]);
  assert.equal(pathA.status, 0, pathA.stderr);
  assert.equal(pathA.fallback, undefined);
});

test('pi-ai/compat resolves like the pi-ai root, as in Pi 1.0.2, on both paths', { skip: piReleaseSupported(realVersion) ? false : `no supported managed Pi at ${realVersionFile}` }, () => {
  const env = { OCTET_PI_AGENT_DIR: '' };
  const pathA = run([fixture('compat-subpath.ts')], { env });
  assert.equal(pathA.status, 0, pathA.stderr);
  assert.equal(describe(pathA.metadata, 'compat-subpath'), 'stream=function');
  const installed = run([fixture('compat-subpath.ts')], { mode: 'installed', env });
  assert.equal(installed.status, 0, installed.stderr);
  assert.equal(describe(installed.metadata, 'compat-subpath'), 'stream=function');
});

test('pi-ai/models resolves through the guarded pi-ai namespace, as Pi 1.4 aliases it', { skip: piReleaseSupported(realVersion) ? false : `no supported managed Pi at ${realVersionFile}` }, () => {
  const env = { OCTET_PI_AGENT_DIR: '' };
  const pathA = run([fixture('models-subpath.ts')], { env });
  assert.equal(pathA.status, 0, pathA.stderr);
  assert.match(describe(pathA.metadata, 'models-subpath'), /^clamp=(bound )?clampThinkingLevel$/);
  const installed = run([fixture('models-subpath.ts')], { mode: 'installed', env });
  assert.equal(installed.status, 0, installed.stderr);
  assert.match(describe(installed.metadata, 'models-subpath'), /^clamp=(bound )?clampThinkingLevel$/);
});

test('provider registry subpath keeps guarded host delegates on both routes and scopes', t => {
  const env = fakeInstall(t);
  for (const mode of ['shims', 'installed']) {
    const result = run([fixture('providers-subpath.ts')], { mode, env });
    assert.equal(result.status, 0, result.stderr);
    assert.equal(describe(result.metadata, 'providers-subpath'), 'guarded=true providers=true');
  }
});

test('pi-agent-core shim resolves on both routes without admitting a second agent loop', t => {
  const env = fakeInstall(t);
  const pathA = run([fixture('agent-core.ts')], { env });
  assert.equal(pathA.status, 0, pathA.stderr);
  assert.equal(describe(pathA.metadata, 'agent-core'), 'agent=function');
  const installed = run([fixture('agent-core.ts')], { mode: 'installed', env });
  assert.equal(installed.status, 0, installed.stderr);
  assert.equal(describe(installed.metadata, 'agent-core'), 'agent=function');
});
