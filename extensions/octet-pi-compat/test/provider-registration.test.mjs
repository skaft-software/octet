import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, writeFile, rm } from 'node:fs/promises';
import { existsSync, readFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { launch } from './helper.mjs';
import { redactProviderError } from '../lib/provider-error-log.mjs';
import { currentModel, modelView, scopedModels, modelRegistry, registerProvider, unregisterProvider, startProviderRegistration, validateProviderInitialization, prepareProviderStream, startProviderStream, cancelProviderStream } from '../lib/providers.mjs';

const definition = streamSimple => ({ baseUrl: 'http://127.0.0.1:9/local/', apiKey: 'explicit-local-dummy', api: 'openai-completions',
  models: [{ id: 'virtual/model', name: 'Virtual Local', reasoning: false, input: ['text', 'image'], cost: { input: 1, output: 2, cacheRead: 0.1, cacheWrite: 0.2 }, contextWindow: 8192, maxTokens: 1024 }], streamSimple });
function fixture() {
  const frames = [], pending = [], store = { controller: new AbortController() };
  const runtime = { initialized: false, stopping: false, features: new Set(['provider_proxy_v1']),
    require: feature => assert.ok(runtime.features.has(feature)), current: () => store,
    assertOwner: value => assert.equal(value, store),
    track: promise => { pending.push(promise); return promise; }, scope: { run: (_, fn) => fn() },
    backgroundError: error => { throw error; },
    transport: { request: async (method, params) => { frames.push({ method, params }); return { revision: 1 }; }, notify: async (method, params) => { frames.push({ method, params }); } },
  };
  return { runtime, frames, pending, store };
}
// Fixture hang guard for cross-process effects (a child file write, a reverse
// registration). The window matches this harness's own 7 s round-trip timeout:
// half a second is below one loaded Node round trip, which made the guard fire
// on work that was still in progress.
async function until(predicate) {
  for (let i = 0; i < 1400; i++) { if (predicate()) return; await new Promise(resolve => setTimeout(resolve, 5)); }
  assert.fail('bounded fixture timeout');
}
async function registered(stream) {
  const value = fixture(); registerProvider(value.runtime, 0, 'pi-local-provider', definition(stream));
  assert.equal(value.frames.length, 0, 'no reverse registration before initialize reply');
  validateProviderInitialization(value.runtime); value.runtime.initialized = true; startProviderRegistration(value.runtime);
  await until(() => value.frames.some(frame => frame.method === 'providers/complete'));
  return value;
}
const request = () => ({ system: 'native system', messages: [{ User: { content: [{ Text: 'native input' }] } }], tools: [], tool_choice: 'auto', stop: [], output_format: { type: 'text' }, reasoning: { type: 'off' }, max_output_tokens: 32, cache_retention: 'short', session_id: null });
function params(value, id = 'stream-1') {
  return { stream_id: id, provider_id: 'pi-local-provider', model_id: value.frames[0].params.models[0].id, request: request(), authorization_lease: null };
}

test('startup batch uses native registration, preserves exact metadata and keeps explicit keys process-local', async () => {
  const value = await registered(() => {}), registration = value.frames[0];
  assert.equal(registration.method, 'providers/register');
  assert.equal(registration.params.provider.auth.kind, 'none');
  assert.equal(registration.params.models[0].api_name, 'virtual/model');
  assert.match(registration.params.models[0].id, /^m-[0-9a-f]{32}$/);
  assert.equal(registration.params.models[0].pi_metadata.pricing.input, 1_000_000);
  assert.deepEqual(registration.params.models[0].pi_metadata.input, ['text', 'image']);
  assert.ok(!JSON.stringify(registration).includes('explicit-local-dummy'));
});

for (const [label, map, expected] of [
  ['undefined', undefined, undefined],
  ['empty', {}, ['off', 'minimal', 'low', 'medium', 'high']],
  ['holes', { off: null, minimal: null, low: 'provider-low', medium: null }, ['low', 'high']],
  ['xhigh only', { xhigh: 'max' }, ['off', 'minimal', 'low', 'medium', 'high', 'xhigh']],
  ['max only', { max: 'provider-maximum' }, ['off', 'minimal', 'low', 'medium', 'high', 'max']],
  ['both', { xhigh: 'provider-xhigh', max: 'provider-max' }, ['off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max']],
  ['undefined member', { off: undefined, max: null }, ['off', 'minimal', 'low', 'medium', 'high']],
]) test(`registered thinking map preserves Pi choices: ${label}`, async () => {
  const value = fixture(), config = definition(() => []);
  Object.assign(config.models[0], { reasoning: true, thinkingLevelMap: map });
  registerProvider(value.runtime, 0, 'pi-local-provider', config);
  value.runtime.initialized = true; startProviderRegistration(value.runtime);
  await until(() => value.frames.some(frame => frame.method === 'providers/complete'));
  assert.deepEqual(value.frames[0].params.models[0].pi_metadata.reasoning_options,
    expected === undefined ? undefined : { values: expected, default: null });
  assert.ok(!JSON.stringify(value.frames[0]).includes('thinkingLevelMap'));
});

test('thinking map survives defensive model views and reaches the custom stream without remapping reasoning', async () => {
  let observed;
  const value = fixture(), map = { off: null, minimal: null, low: 'provider-low', medium: null, high: 'provider-high', xhigh: 'max', max: 'provider-maximum' };
  const config = definition((model, _, options) => {
    observed = { model, reasoning: options.reasoning };
    return (async function* () {
      yield { type: 'start', partial: { content: [] } };
      yield { type: 'done', reason: 'stop', message: { content: [], usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0 } } };
    })();
  });
  Object.assign(config.models[0], { reasoning: true, thinkingLevelMap: map });
  registerProvider(value.runtime, 0, 'pi-local-provider', config);
  value.runtime.initialized = true; startProviderRegistration(value.runtime);
  await until(() => value.frames.some(frame => frame.method === 'providers/complete'));
  const view = { provider: 'pi-local-provider', id: 'virtual/model', api: 'openai-completions', reasoning: true, input: ['text', 'image'], context_window: 8192, max_tokens: 1024 };
  const facts = { model_view: view, pi_models: { available_models: [view], all_models: [view], scoped_models: [{ model: view }] } };
  const registry = modelRegistry(() => facts, value.runtime);
  for (const model of [modelView(view, value.runtime), currentModel(facts, value.runtime), scopedModels(facts, value.runtime)[0].model,
    registry.find(view.provider, view.id), registry.getAll()[0], registry.getAvailable()[0]]) {
    assert.deepEqual(model.thinkingLevelMap, map);
    model.thinkingLevelMap.xhigh = 'mutated';
  }
  const input = params(value); input.request.reasoning = { type: 'effort', value: 'xhigh' };
  await prepareProviderStream(value.runtime, input, value.store); startProviderStream(value.runtime, 'stream-1');
  await until(() => value.frames.some(frame => frame.params.kind === 'finished'));
  assert.deepEqual(observed.model.thinkingLevelMap, map);
  assert.equal(observed.reasoning, 'xhigh');
});

test('invalid or unselectable thinking maps refuse before registration', () => {
  for (const map of [null, [], { unknown: 'high' }, { high: 42 }, { high: () => 'high' },
    { off: null, minimal: null, low: null, medium: null, high: null, xhigh: null, max: null }]) {
    const { runtime } = fixture(), config = definition(() => []);
    Object.assign(config.models[0], { reasoning: true, thinkingLevelMap: map });
    assert.throws(() => registerProvider(runtime, 0, 'pi-local-provider', config), /thinkingLevelMap/);
  }
});

test('replacement uses native update, unregister uses native owner-fenced removal', async () => {
  const value = await registered(() => {});
  registerProvider(value.runtime, 0, 'pi-local-provider', definition(() => {})); await Promise.all(value.pending);
  assert.equal(value.frames.at(-1).method, 'providers/update');
  unregisterProvider(value.runtime, 0, 'pi-local-provider'); await Promise.all(value.pending);
  assert.equal(value.frames.at(-1).method, 'providers/unregister');
  await assert.rejects(prepareProviderStream(value.runtime, params(value), value.store), /route unavailable/);
});

for (const choice of ['auto', 'none']) test(`custom stream receives logical selection, canonical context and only the explicitly supplied key with ${choice}`, async () => {
  let observed;
  const value = await registered((model, context, options) => (async function* () {
    observed = { model, context, key: options.apiKey };
    const partial = { content: [{ type: 'text', text: '' }] };
    yield { type: 'start', partial };
    yield { type: 'text_start', contentIndex: 0, partial };
    partial.content[0].text = 'local'; yield { type: 'text_delta', contentIndex: 0, delta: 'local', partial };
    yield { type: 'text_end', contentIndex: 0, content: 'local', partial };
    yield { type: 'done', reason: 'stop', message: { content: partial.content, usage: { input: 1, output: 2, cacheRead: 0, cacheWrite: 0, totalTokens: 3 } } };
  })());
  const input = params(value); input.request.tool_choice = choice;
  assert.deepEqual(await prepareProviderStream(value.runtime, input, value.store), { stream_id: 'stream-1', accepted: true });
  assert.equal(observed, undefined, 'callback starts only after host stream acceptance reply');
  startProviderStream(value.runtime, 'stream-1');
  await until(() => value.frames.some(frame => frame.params.kind === 'finished'));
  assert.equal(observed.model.id, 'virtual/model'); assert.equal(observed.key, 'explicit-local-dummy');
  // Pi 1.0.2 hands providers a transcript context: an optional leading system
  // message carries prompt/tools, never separate systemPrompt/tools fields.
  assert.deepEqual(Object.keys(observed.context), ['messages']);
  const users = observed.context.messages.filter(message => message.role === 'user');
  assert.equal(users[0].content[0].text, 'native input');
  assert.ok(observed.context.messages.every((message, index) => message.role !== 'system' || index === 0));
  assert.equal(observed.context.messages[0].role === 'system' ? observed.context.messages[0].toolsAdded : undefined, undefined);
  const events = value.frames.filter(frame => frame.method === 'provider/event');
  assert.deepEqual(events.map(frame => frame.params.kind), ['started', 'text_start', 'text_delta', 'text_end', 'usage', 'finished']);
  assert.deepEqual(events.map(frame => frame.params.sequence), [0, 1, 2, 3, 4, 5]);
});

for (const [label, settings, expected] of [
  ['defaults', {}, [300000, undefined, undefined, 60000]],
  ['disabled', { httpIdleTimeoutMs: ' DISABLED ', websocketConnectTimeoutMs: 'disabled' }, [2147483647, 0, undefined, 60000]],
  ['zero', { httpIdleTimeoutMs: 0 }, [2147483647, undefined, undefined, 60000]],
  ['numeric strings', { httpIdleTimeoutMs: ' 1234.9 ', websocketConnectTimeoutMs: '42.9' }, [1234, 42, undefined, 60000]],
  ['fractional', { httpIdleTimeoutMs: 1234.9, websocketConnectTimeoutMs: 42.9 }, [1234, 42, undefined, 60000]],
  ['empty', { httpIdleTimeoutMs: ' ', websocketConnectTimeoutMs: '' }, [300000, undefined, undefined, 60000]],
  ['negative', { httpIdleTimeoutMs: -1, websocketConnectTimeoutMs: '-2' }, [300000, undefined, undefined, 60000]],
  ['nonfinite strings', { httpIdleTimeoutMs: 'Infinity', websocketConnectTimeoutMs: 'NaN' }, [300000, undefined, undefined, 60000]],
  ['wrong types', { httpIdleTimeoutMs: true, websocketConnectTimeoutMs: {} }, [300000, undefined, undefined, 60000]],
  ['null', { httpIdleTimeoutMs: null, websocketConnectTimeoutMs: null }, [300000, undefined, undefined, 60000]],
  ['provider overrides', { httpIdleTimeoutMs: 9000, retry: { provider: { timeoutMs: 2000, maxRetries: 3, maxRetryDelayMs: 500 } } }, [2000, undefined, 3, 500]],
  ['zero overrides', { retry: { provider: { timeoutMs: 0, maxRetries: 0, maxRetryDelayMs: 0 } } }, [0, undefined, 0, 0]],
]) test(`custom stream preserves Pi request options without an installed runtime: ${label}`, async () => {
  let observed;
  const value = await registered((_, __, options) => {
    observed = options;
    return [];
  });
  value.store.state = { host: { settings } };
  await prepareProviderStream(value.runtime, params(value), value.store);
  startProviderStream(value.runtime, 'stream-1');
  await until(() => observed !== undefined);
  assert.deepEqual([observed.timeoutMs, observed.websocketConnectTimeoutMs, observed.maxRetries, observed.maxRetryDelayMs], expected);
});

test('a none constraint with declared tools is refused before custom stream execution', async () => {
  const value = await registered(() => { assert.fail('constrained tools cannot enter a custom callback'); });
  const input = params(value); input.request.tool_choice = 'none';
  input.request.tools = [{ name: 'forbidden', description: 'not callable', parameters: { type: 'object' } }];
  await assert.rejects(prepareProviderStream(value.runtime, input, value.store), /provider request/);
  assert.equal(value.frames.some(frame => frame.method === 'provider/event'), false);
});

test('a tool with constrained sampling reaches the custom stream instead of failing the turn', async () => {
  // Pi's transcript context carries `constrainedSampling` on a tool (shims/pi-1.0.2/ai/transcript.mjs:97); a
  // provider uses or ignores it. Refusing the request failed every turn while octet-codemode was enabled.
  let observed;
  const value = await registered((model, context) => { observed = context; return []; });
  const input = params(value), sampling = { type: 'grammar', strict: 'prefer' };
  input.request.tools = [{ name: 'codemode', description: 'run code', parameters: { type: 'object' }, async: false, constrained_sampling: sampling }];
  assert.deepEqual(await prepareProviderStream(value.runtime, input, value.store), { stream_id: 'stream-1', accepted: true });
  startProviderStream(value.runtime, 'stream-1');
  await until(() => observed !== undefined);
  const declared = JSON.stringify(observed);
  assert.match(declared, /"name":"codemode"/);
  assert.match(declared, /"constrainedSampling":\{"type":"grammar","strict":"prefer"\}/);
});

test('a tool result announcing tools added mid-turn reaches the custom stream with those tools callable', async () => {
  // An MCP server that finishes connecting during a turn adds tools; octet marks the next tool
  // result with `added_tool_names` and sends the full new tool list with the request. Pi's
  // context has no such field (its tools ride in context.tools), so the request must not be refused.
  let observed;
  const value = await registered((model, context) => { observed = context; return []; });
  const input = params(value);
  input.request.messages = [
    { User: { content: [{ Text: 'read the README' }] } },
    { Assistant: { model: 'virtual/model', protocol: 'extension_stream', content: [{ ToolCall: { id: 'call-1', name: 'read', arguments_json: '{"path":"README.md"}' } }] } },
    { User: { content: [{ ToolResult: { tool_call_id: 'call-1', content: [{ Text: 'hello' }], is_error: false, added_tool_names: ['mcp_search'] } }] } },
  ];
  input.request.tools = [
    { name: 'read', description: 'read a file', parameters: { type: 'object' }, async: false },
    { name: 'mcp_search', description: 'search code', parameters: { type: 'object' }, async: false },
  ];
  assert.deepEqual(await prepareProviderStream(value.runtime, input, value.store), { stream_id: 'stream-1', accepted: true });
  startProviderStream(value.runtime, 'stream-1');
  await until(() => observed !== undefined);
  const context = JSON.stringify(observed);
  assert.match(context, /"name":"mcp_search"/, 'the added tool is callable in this request');
  assert.match(context, /"role":"toolResult","toolCallId":"call-1","toolName":"read"/);
  assert.doesNotMatch(context, /added_tool_names|addedToolNames/);
});

test('octet-codemode\'s real tool declaration reaches the custom stream', async () => {
  // The exact shape and grammar text octet-codemode publishes (extensions/octet-codemode/src/extension/boundaries.rs
  // `negotiated tools`): a grammar-variant table, not a bare flag. The model-facing tool must survive the adapter.
  const { CODEMODE_SOURCE_GRAMMAR } = await import(pathToFileURL(join(import.meta.dirname, '../../octet-codemode/vendor/pi-codemode/dist/source.js')).href);
  assert.ok(CODEMODE_SOURCE_GRAMMAR.length > 100, 'the real grammar is read, not a stub');
  let observed;
  const value = await registered((model, context) => { observed = context; return []; });
  const input = params(value);
  input.request.tools = [{ name: 'codemode', description: 'Run JavaScript that calls the other tools.', async: false,
    parameters: { type: 'object', properties: { code: { type: 'string', maxLength: 65536 } }, required: ['code'], additionalProperties: false },
    constrained_sampling: { type: 'grammar', variants: { openai_lark: CODEMODE_SOURCE_GRAMMAR } } }];
  assert.deepEqual(await prepareProviderStream(value.runtime, input, value.store), { stream_id: 'stream-1', accepted: true });
  startProviderStream(value.runtime, 'stream-1');
  await until(() => observed !== undefined);
  const tool = observed.messages.flatMap(message => message.toolsAdded ?? []).find(candidate => candidate.name === 'codemode');
  assert.ok(tool, 'the tool reaches the provider callback');
  assert.equal(tool.constrainedSampling.variants.openai_lark, CODEMODE_SOURCE_GRAMMAR);
  assert.deepEqual(tool.parameters.required, ['code']);
});

test('an async tool is still refused because the provider cannot be told it is deferred', async () => {
  const value = await registered(() => { assert.fail('async tools cannot enter a custom callback'); });
  const input = params(value);
  input.request.tools = [{ name: 'later', description: 'deferred', parameters: { type: 'object' }, async: true }];
  await assert.rejects(prepareProviderStream(value.runtime, input, value.store), /async/);
});

test('a provider error is kept in a private local log, redacted, while the host sees only a generic error', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'octet-provider-error-log-')), previous = process.env.OCTET_PI_COMPAT_CACHE;
  process.env.OCTET_PI_COMPAT_CACHE = directory;
  try {
    const value = await registered(() => (async function* () {
      yield { type: 'error', reason: 'error', error: { errorMessage: 'upstream said: thinking cannot be disabled; Authorization: Bearer sk-live-0123456789abcdef0123 api_key=hunter2hunter2' } };
    })());
    await prepareProviderStream(value.runtime, params(value), value.store);
    startProviderStream(value.runtime, 'stream-1');
    await until(() => value.frames.some(frame => frame.params.kind === 'error'));
    const logged = readFileSync(join(directory, 'provider-errors.log'), 'utf8');
    assert.match(logged, /pi-local-provider upstream said: thinking cannot be disabled/);
    assert.doesNotMatch(logged, /sk-live-0123|hunter2/);
    assert.deepEqual(value.frames.filter(frame => frame.params?.kind === 'error').map(frame => frame.params.payload), [{}]);
    assert.equal(logged.trimEnd().split('\n').length, 1);
  } finally {
    if (previous === undefined) delete process.env.OCTET_PI_COMPAT_CACHE; else process.env.OCTET_PI_COMPAT_CACHE = previous;
    await rm(directory, { recursive: true, force: true });
  }
});

test('the first provider error tells the user where the reason was logged, once per provider', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'octet-provider-error-hint-')), previous = process.env.OCTET_PI_COMPAT_CACHE;
  process.env.OCTET_PI_COMPAT_CACHE = directory;
  try {
    const value = await registered(() => (async function* () {
      yield { type: 'error', reason: 'error', error: { errorMessage: 'secret upstream detail sk-live-0123456789abcdef0123' } };
    })());
    for (const id of ['stream-1', 'stream-2']) {
      await prepareProviderStream(value.runtime, params(value, id), value.store);
      startProviderStream(value.runtime, id);
      await until(() => value.frames.some(frame => frame.params?.stream_id === id && frame.params.kind === 'error'));
    }
    const notices = value.frames.filter(frame => frame.method === 'notification');
    assert.equal(notices.length, 1);
    assert.equal(notices[0].params.level, 'warning');
    assert.ok(notices[0].params.message.includes(join(directory, 'provider-errors.log')));
    assert.match(notices[0].params.message, /pi-local-provider/);
    assert.doesNotMatch(notices[0].params.message, /secret upstream detail|sk-live/);
  } finally {
    if (previous === undefined) delete process.env.OCTET_PI_COMPAT_CACHE; else process.env.OCTET_PI_COMPAT_CACHE = previous;
    await rm(directory, { recursive: true, force: true });
  }
});

test('the provider error log never keeps a credential, whatever its shape', () => {
  const secrets = ['eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.c2lnbmF0dXJl', 'abcdefghijklmnopqrstuvwxyz0123', 'QWxhZGRpbjpvcGVuIHNlc2FtZQ', 'AbCdEf0123456789xyz', 'sk-ant-oat01-0123456789abcdef'];
  const lines = [
    `Authorization: Bearer ${secrets[0]}`,
    `{"authorization":"Bearer ${secrets[1]}"}`,
    `authorization: Basic ${secrets[2]}`,
    `cookie: session=${secrets[3]}`,
    `set-cookie: sid=${secrets[3]}; Path=/`,
    `proxy-authorization: Bearer ${secrets[1]}`,
    `token ${secrets[4]}`,
  ];
  for (const line of lines) {
    const redacted = redactProviderError(`upstream rejected the request; ${line}`);
    for (const secret of secrets) assert.ok(!redacted.includes(secret), `${line} -> ${redacted}`);
    assert.match(redacted, /upstream rejected the request/);
  }
});

test('the provider error log drops keys in URLs, bare tokens, vendor key formats and every cookie', () => {
  const cases = [
    ['GET https://generativelanguage.googleapis.com/v1beta/models/x:generate?alt=sse&key=AIzaSyA1234567890abcdefghijklmnopqrs failed', 'AIzaSyA1234567890'],
    ['POST /v1/x?access_token=ya29.a0Abc123def456ghi789 returned 401', 'ya29.a0Abc123'],
    ['token eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.c2lnbmF0dXJl is expired', 'eyJhbGciOiJIUzI1NiJ9'],
    ['invalid credential github_pat_11ABCDEFG0123456789_abcdefghijklmnop', 'github_pat_11ABCDEFG'],
    ['AWS key AKIAIOSFODNN7EXAMPLE is not authorized', 'AKIAIOSFODNN7EXAMPLE'],
    ['could not reach https://user:hunter2pass@proxy.example/v1', 'hunter2pass'],
    ['Cookie: a=first; other=second-value; third=third-value', 'second-value'],
    ['Cookie: a=first; other=second-value; third=third-value', 'third-value'],
    ['slack xoxb-1234567890-abcdefghijkl rejected', 'xoxb-1234567890'],
  ];
  for (const [line, secret] of cases) {
    const redacted = redactProviderError(line);
    assert.ok(!redacted.includes(secret), `${line} -> ${redacted}`);
    assert.match(redacted, /\[redacted\]/, line);
  }
  // Ordinary error words stay readable.
  for (const plain of ['rate limit for model claude-sonnet-4-5: token budget exceeded', 'the key is missing from the request body', '{"error":{"message":"Invalid API key"}}']) {
    assert.equal(redactProviderError(plain), plain);
  }
});

test('a request the adapter refuses before the provider runs is logged and pointed to like a provider error', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'octet-provider-refusal-log-')), previous = process.env.OCTET_PI_COMPAT_CACHE;
  process.env.OCTET_PI_COMPAT_CACHE = directory;
  try {
    const value = await registered(() => { assert.fail('a refused request never reaches the provider'); });
    const input = params(value);
    input.request.tools = [{ name: 'later', description: 'deferred', parameters: { type: 'object' }, async: true }];
    await assert.rejects(prepareProviderStream(value.runtime, input, value.store), /async/);
    const logged = readFileSync(join(directory, 'provider-errors.log'), 'utf8');
    assert.match(logged, /pi-local-provider .*async/);
    const notices = value.frames.filter(frame => frame.method === 'notification');
    assert.equal(notices.length, 1);
    assert.ok(notices[0].params.message.includes(join(directory, 'provider-errors.log')));
  } finally {
    if (previous === undefined) delete process.env.OCTET_PI_COMPAT_CACHE; else process.env.OCTET_PI_COMPAT_CACHE = previous;
    await rm(directory, { recursive: true, force: true });
  }
});

test('oversized native payload becomes a contiguous terminal error, not an invalid wire frame', async () => {
  const value = await registered(() => (async function* () {
    const partial = {content:[{type:'text',text:''}]};
    yield {type:'start',partial};
    yield {type:'text_start',contentIndex:0,partial};
    yield {type:'text_delta',contentIndex:0,delta:'x'.repeat(70000),partial};
  })());
  await prepareProviderStream(value.runtime, params(value), value.store);
  startProviderStream(value.runtime, 'stream-1');
  await until(() => value.frames.some(frame => frame.params.kind === 'error'));
  const events = value.frames.filter(frame => frame.method === 'provider/event');
  assert.deepEqual(events.map(frame => [frame.params.sequence,frame.params.kind]), [[0,'started'],[1,'text_start'],[2,'error']]);
});

test('native cancellation aborts the callback signal without waiting for an uncooperative iterator', async () => {
  let signal;
  const value = await registered((_, __, options) => { signal = options.signal; return { [Symbol.asyncIterator]() { return this; }, next: () => new Promise(() => {}), return: () => new Promise(() => {}) }; });
  await prepareProviderStream(value.runtime, params(value), value.store); startProviderStream(value.runtime, 'stream-1');
  assert.equal(signal.aborted, false); cancelProviderStream(value.runtime, 'stream-1'); assert.equal(signal.aborted, true);
});

// Pi passes a registered provider's stream only the options it sets; the
// installed Pi's own stream helpers read optional ones (headers, env, fetch,
// samplingParams, ...) and expect undefined. Reading an unset option must not
// fail the stream with unsupported_feature.
test('a custom stream reading an option Pi does not set gets undefined instead of failing', async () => {
  let observed;
  const value = await registered((_, __, options) => {
    observed = ['headers', 'env', 'fetch', 'samplingParams', 'metadata', 'transport'].map(key => options[key]);
    return { [Symbol.asyncIterator]() { return this; }, next: () => new Promise(() => {}) };
  });
  await prepareProviderStream(value.runtime, params(value), value.store);
  startProviderStream(value.runtime, 'stream-1');
  await until(() => observed !== undefined);
  assert.deepEqual(observed, [undefined, undefined, undefined, undefined, undefined, undefined]);
  assert.equal(value.frames.some(frame => frame.params?.kind === 'error'), false);
  cancelProviderStream(value.runtime, 'stream-1');
});

// Pi's OpenAI Responses stream names a tool call `${call_id}|${item_id}`
// (pi-ai api/openai-responses-shared.js); the id must reach the host unchanged.
test('a tool call id containing "|" (Pi Responses ids) is forwarded, not refused', async () => {
  const id = 'call_abc|fc_123';
  const call = { type: 'toolCall', id, name: 'probe', arguments: { n: 1 } };
  const usage = { input: 1, output: 1, cacheRead: 0, cacheWrite: 0, totalTokens: 2 };
  const value = await registered(() => (async function* () {
    const partial = { content: [call] };
    yield { type: 'start', partial };
    yield { type: 'toolcall_start', contentIndex: 0, partial };
    yield { type: 'toolcall_delta', contentIndex: 0, delta: '{"n":1}', partial };
    yield { type: 'toolcall_end', contentIndex: 0, toolCall: call, partial };
    yield { type: 'done', reason: 'toolUse', message: { content: [call], usage } };
  })());
  await prepareProviderStream(value.runtime, params(value), value.store);
  startProviderStream(value.runtime, 'stream-1');
  await until(() => value.frames.some(frame => frame.params?.kind === 'finished' || frame.params?.kind === 'error'));
  const events = value.frames.filter(frame => frame.method === 'provider/event').map(frame => frame.params);
  assert.equal(events.some(event => event.kind === 'error'), false, JSON.stringify(events));
  assert.equal(events.find(event => event.kind === 'tool_call_start').payload.id, id);
});

for (const operation of ['replace', 'remove']) test(`acknowledged native ${operation} aborts an already accepted custom callback`, async () => {
  let signal;
  const value = await registered((_, __, options) => { signal = options.signal; return { [Symbol.asyncIterator]() { return this; }, next: () => new Promise(() => {}) }; });
  await prepareProviderStream(value.runtime, params(value), value.store);
  startProviderStream(value.runtime, 'stream-1');
  assert.equal(signal.aborted, false);
  if (operation === 'replace') registerProvider(value.runtime, 0, 'pi-local-provider', definition(() => {}));
  else unregisterProvider(value.runtime, 0, 'pi-local-provider');
  await Promise.all(value.pending);
  assert.equal(signal.aborted, true);
});

test('real adapter transport streams and cancels with no Pi installation or user setup', async t => {
  const directory = await mkdtemp(join(tmpdir(), 'pi-provider-wire-'));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const entry = join(directory, 'provider.mjs');
  const provider = definition(undefined);
  const cancelledPath = join(directory, 'cancelled.txt');
  await writeFile(entry, `import { writeFileSync } from 'node:fs';
  export default pi => pi.registerProvider('pi-local-provider', {
    ${JSON.stringify(provider).slice(1, -1)},
    streamSimple: (_, context, options) => (async function* () {
      if (options.apiKey !== 'explicit-local-dummy') throw new Error('local key missing');
      if (options.timeoutMs !== 300000 || options.maxRetryDelayMs !== 60000) throw new Error('Pi request defaults missing');
      if (context.messages[1]?.content[0]?.text !== 'native input') throw new Error('canonical context missing');
      const partial = { content: [{type:'text',text:''}] };
      if ((context.messages[0]?.role === 'system' ? context.messages[0].content : undefined) === 'cancel-native') {
        // The host may cancel while this generator is still suspended at
        // 'start' (the adapter then closes it with return()), or after it
        // resumes; record the observed abort either way.
        try {
          yield {type:'start',partial};
          if (!options.signal.aborted) await new Promise(resolve => options.signal.addEventListener('abort', resolve, {once:true}));
        } finally {
          writeFileSync(${JSON.stringify(cancelledPath)}, String(options.signal.aborted));
        }
        return;
      }
      yield {type:'start',partial};
      yield {type:'text_start',contentIndex:0,partial};
      partial.content[0].text = 'local';
      yield {type:'text_delta',contentIndex:0,delta:'local',partial};
      yield {type:'text_end',contentIndex:0,content:'local',partial};
      yield {type:'done',reason:'stop',message:{content:partial.content,usage:{input:1,output:2,cacheRead:0,cacheWrite:0,totalTokens:3}}};
    })()
  });`);
  // Also deny managed-local runtime imports when a developer has optional Pi
  // packages in node_modules; an empty HOME alone does not isolate that path.
  const guard = join(directory, 'no-pi-runtime.mjs');
  await writeFile(guard, String.raw`import { registerHooks } from 'node:module';
    registerHooks({ resolve(specifier, context, nextResolve) {
      if (context.parentURL?.endsWith('/shims/local-pi.mjs') && /[\\/]dist[\\/]/.test(specifier)) {
        throw new Error('installed Pi runtime is unavailable in this fixture');
      }
      return nextResolve(specifier, context);
    } });`);
  const peer = launch(t, [entry], { env: { HOME: directory, OCTET_PI_AGENT_DIR: join(directory, 'no-pi'), NODE_PATH: '', NODE_OPTIONS: `--import=${pathToFileURL(guard).href}` } });
  await peer.init(['provider_proxy_v1']);
  const registration = await peer.wait(frame => frame.method === 'providers/register');
  assert.ok(!JSON.stringify(registration).includes('explicit-local-dummy'));
  peer.send({jsonrpc:'2.0',id:registration.id,result:{revision:1,provider_ids:['pi-local-provider'],model_ids:[registration.params.models[0].id]}});
  await peer.wait(frame => frame.method === 'providers/complete');
  const streamId = 'native-stream-1';
  const accepted = await peer.request('provider/stream', {stream_id:streamId,provider_id:'pi-local-provider',model_id:registration.params.models[0].id,request:request()}).response;
  assert.deepEqual(accepted.result, {stream_id:streamId,accepted:true}, JSON.stringify(accepted));
  for (const [sequence, kind] of ['started','text_start','text_delta','text_end','usage','finished'].entries()) {
    const event = await peer.wait(frame => frame.method === 'provider/event' && frame.params.sequence === sequence);
    assert.equal(event.params.stream_id, streamId);
    assert.equal(event.params.kind, kind);
  }
  const cancellationId = 'native-stream-cancel';
  const cancellation = await peer.request('provider/stream', {stream_id:cancellationId,provider_id:'pi-local-provider',model_id:registration.params.models[0].id,request:{...request(),system:'cancel-native'}}).response;
  assert.deepEqual(cancellation.result, {stream_id:cancellationId,accepted:true});
  await peer.wait(frame => frame.method === 'provider/event' && frame.params.stream_id === cancellationId && frame.params.kind === 'started');
  peer.notify('provider/cancel', {stream_id:cancellationId,reason:'local test cancellation'});
  await until(() => existsSync(cancelledPath));
  assert.equal(readFileSync(cancelledPath, 'utf8'), 'true');
  await peer.close();
});

test('unsupported credential/transport fields fail rather than get silently dropped', () => {
  const { runtime } = fixture();
  assert.throws(() => registerProvider(runtime, 0, 'pi-local-provider', { ...definition(() => {}), oauth: {} }), /unsupported/);
  assert.throws(() => registerProvider(runtime, 0, 'pi-local-provider', { ...definition(() => {}), baseUrl: 'https://example.invalid/?api_key=secret' }), /unsupported/);
  assert.throws(() => registerProvider(runtime, 0, 'pi-local-provider', { ...definition(() => {}), streamSimple: undefined }), /unsupported/);
});

// workflow reads these in session_start: Pi's registry answers synchronously
// with every extension-registered provider and the config it was given.
test('modelRegistry lists registered provider ids and returns their configs', async () => {
  const value = await registered(() => {});
  const registry = modelRegistry(() => ({}), value.runtime);
  assert.deepEqual(registry.getRegisteredProviderIds(), ['pi-local-provider']);
  assert.equal(registry.getRegisteredProviderConfig('pi-local-provider').baseUrl, 'http://127.0.0.1:9/local/');
  assert.equal(registry.getRegisteredProviderConfig('missing'), undefined);
  unregisterProvider(value.runtime, 0, 'pi-local-provider'); await Promise.all(value.pending);
  assert.deepEqual(registry.getRegisteredProviderIds(), []);
});


test('model provider is rebased and per-model baseUrl overrides provider endpoint', async () => {
  let selected;
  const value = fixture(), config = definition((model) => { selected = model; return []; });
  config.models[0].provider = 'ignored-provider';
  config.models[0].baseUrl = 'https://model.invalid/v1/';
  registerProvider(value.runtime, 0, 'pi-local-provider', config);
  value.runtime.initialized = true; startProviderRegistration(value.runtime);
  await until(() => value.frames.some(frame => frame.method === 'providers/complete'));
  assert.equal(value.frames[0].params.models[0].pi_metadata.base_url, 'https://model.invalid/v1/');
  await prepareProviderStream(value.runtime, params(value), value.store);
  startProviderStream(value.runtime, 'stream-1');
  await until(() => selected !== undefined);
  assert.equal(selected.provider, 'pi-local-provider');
  assert.equal(selected.baseUrl, 'https://model.invalid/v1/');
});

test('custom stream opaque endpoint labels remain data without granting HTTP authority', async () => {
  const value = fixture(), config = definition(() => []);
  config.baseUrl = 'claude-bridge';
  registerProvider(value.runtime, 0, 'pi-local-provider', config);
  value.runtime.initialized = true; startProviderRegistration(value.runtime);
  await until(() => value.frames.some(frame => frame.method === 'providers/complete'));
  assert.equal(value.frames[0].params.models[0].pi_metadata.base_url, 'claude-bridge');
});
