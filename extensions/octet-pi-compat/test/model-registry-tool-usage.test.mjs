import test from 'node:test';
import assert from 'node:assert/strict';
import { Runtime } from '../lib/runtime.mjs';
import { modelRegistry } from '../lib/providers.mjs';
import { host } from './helper.mjs';

const owner = { session_id: 'usage-session', extension_instance_id: 'usage-instance', process_generation: 1 };
const terminal = () => ({ message: { content: [{ Text: 'advice' }], model: 'native-model', protocol: 'open_ai_chat' },
  usage: { input_tokens: 2, output_tokens: 3, cache_read_tokens: 0, cache_write_tokens: 0, cache_write_1h_tokens: 0, reasoning_tokens: 0, total_tokens: 5 },
  cost: { input: 2, output: 3, reasoning: 0, cache_read: 0, cache_write: 0, total: 5, total_picodollars_remainder: 123 },
  stop_reason: 'end_turn', timestamp: 42 });

function fixture(t, execute, nativeResult = terminal) {
  const replies = [], calls = [];
  let runtime;
  const transport = { childId: 0, closed: false,
    send: async frame => { replies.push(frame); }, settleParent() {}, cancel() {},
    notify: async () => {},
    async request(method, params) {
      this.childId++;
      calls.push({ method, params });
      assert.equal(method, 'provider/infer');
      const events = [['started', {}], ['text_start', { index: 0 }], ['text_delta', { index: 0, delta: 'advice' }], ['text_end', { index: 0 }]];
      for (const [sequence, [kind, payload]] of events.entries()) await runtime.receive({ jsonrpc: '2.0', method: 'provider/infer_event',
        params: { inference_id: params.inference_id, sequence, kind, payload } });
      return nativeResult();
    },
  };
  runtime = new Runtime({ extensions: [] }, transport);
  runtime.initialized = true;
  runtime.features.add('nested_inference_v1');
  const context = { resource_owner: owner, workspace: '/tmp', host: { ...host, has_ui: false } };
  runtime.bind({ context }, { id: 0, method: 'command/execute' });
  const registry = modelRegistry(() => ({ pi_models: { all_models: [host.model_view] } }), runtime);
  const consult = async () => registry.streamSimple(host.model_view, { messages: [{ role: 'user', content: 'question', timestamp: 1 }] }).result();
  runtime.tools.set('consult', { factory: 0, definition: { name: 'consult', description: 'Consult', parameters: { type: 'object' },
    execute: () => execute({ consult, runtime }) } });
  t.after(() => runtime.uninstallChildren());
  return { runtime, calls, async call(id = 7) {
    await runtime.receive({ jsonrpc: '2.0', id, method: 'tool/call', params: { name: 'consult', arguments: {}, context } });
    return replies.at(-1);
  } };
}

function response(usage) {
  return { content: [{ type: 'text', text: 'advice' }], details: { usage }, structuredContent: { usage }, usage };
}

test('real Runtime tool call accepts an exact settled registry usage echo without ToolOutput accounting', async t => {
  let reported;
  const value = fixture(t, async ({ consult }) => {
    const result = await consult();
    reported = structuredClone(result.usage);
    return response(reported);
  });
  const reply = await value.call();
  assert.equal(reply.error, undefined, JSON.stringify(reply));
  assert.equal(value.calls.length, 1);
  assert.equal(value.calls[0].params.parent_request_id, 7);
  assert.deepEqual(reply.result.metadata.pi_details.usage, reported);
  assert.deepEqual(reply.result.structured_content.usage, reported);
  assert.equal(Object.hasOwn(reply.result, 'usage'), false, 'native inference already owns the authoritative usage');
  assert.equal(Object.hasOwn(reply.result.metadata, 'pi_usage'), false, 'no ToolOutput usage mirror');
});

const native = (input, output) => ({ input_tokens: input, output_tokens: output, cache_read_tokens: 0, cache_write_tokens: 0,
  cache_write_1h_tokens: 0, reasoning_tokens: 0, total_tokens: input + output });
const external = { input: 2, output: 3, cacheRead: 0, cacheWrite: 0, totalTokens: 5, cost: { input: 2, output: 3, cacheRead: 0, cacheWrite: 0, total: 5 } };

for (const [name, change, counted] of [
  ['more input tokens', usage => { usage.input++; usage.totalTokens++; }, native(1, 0)],
  ['external tokens on top', usage => { usage.output += 7; usage.totalTokens += 7; }, native(0, 7)],
  // octet priced the native answer itself, and reads tokens only.
  ['another cost', usage => { usage.cost.total++; }, undefined],
  ['unknown fields', usage => { usage.external = true; }, undefined],
]) test(`a tool that reports its nested answer with ${name} is charged only for the difference`, async t => {
  const value = fixture(t, async ({ consult }) => {
    const result = await consult();
    change(result.usage);
    return response(result.usage);
  });
  const reply = await value.call();
  assert.equal(reply.error, undefined, JSON.stringify(reply));
  assert.deepEqual(reply.result.usage, counted);
});

test('a tool that reports the sum of its nested answers is not charged twice', async t => {
  const value = fixture(t, async ({ consult }) => {
    const [first, second] = [(await consult()).usage, (await consult()).usage];
    return response({ ...first, input: first.input + second.input, output: first.output + second.output, totalTokens: first.totalTokens + second.totalTokens });
  });
  const reply = await value.call();
  assert.equal(reply.error, undefined, JSON.stringify(reply));
  assert.equal(value.calls.length, 2);
  assert.equal(Object.hasOwn(reply.result, 'usage'), false);
});

// Pi adds a tool result's usage to the session totals as reported
// (packages/coding-agent/src/core/agent-session.ts:4476-4480).
test('usage a tool spent outside octet is counted and kept for result hooks', async t => {
  const value = fixture(t, async () => response(external));
  const reply = await value.call();
  assert.equal(reply.error, undefined, JSON.stringify(reply));
  assert.deepEqual(reply.result.usage, native(2, 3));
  assert.deepEqual(reply.result.metadata.pi_usage, external);
  assert.deepEqual(reply.result.content, [{ type: 'text', text: 'advice' }]);
});

test('cache and reasoning detail is kept when a tool reports it', async t => {
  const value = fixture(t, async () => response({ ...external, cacheRead: 4, cacheWrite: 6, cacheWrite1h: 1, reasoning: 2, totalTokens: 15 }));
  assert.deepEqual((await value.call()).result.usage, { ...native(2, 3), cache_read_tokens: 4, cache_write_tokens: 6, cache_write_1h_tokens: 1, reasoning_tokens: 2, total_tokens: 15 });
});

for (const [name, usage] of [
  ['a negative count', { ...external, input: -1 }],
  ['a fraction', { ...external, output: 1.5 }],
  ['a missing count', { input: 1 }],
  ['a subset larger than its total', { ...external, reasoning: 9 }],
  ['text', 'PRIVATE usage'],
]) test(`${name} as usage never costs the user a finished result`, async t => {
  const value = fixture(t, async () => ({ ...response(external), usage }));
  const warned = [];
  value.runtime.config.extensions = ['/reviewed/consult.ts'];
  value.runtime.issues.publish = issues => { warned.push(...issues); };
  const reply = await value.call();
  assert.equal(reply.error, undefined, JSON.stringify(reply));
  assert.deepEqual(reply.result.content, [{ type: 'text', text: 'advice' }]);
  assert.equal(Object.hasOwn(reply.result, 'usage'), false);
  assert.equal(warned.length, 1);
  assert.match(warned[0].reason, /usage that octet could not read, so it was not counted/);
  assert.doesNotMatch(JSON.stringify(warned), /PRIVATE/);
});

test('a nested answer that failed takes nothing off the reported usage', async t => {
  const failed = fixture(t, async ({ consult }) => {
    assert.equal((await consult()).stopReason, 'error');
    return response(external);
  }, () => { throw Error('private provider failure'); });
  const reply = await failed.call();
  assert.deepEqual(reply.result.usage, native(2, 3));
  assert.doesNotMatch(JSON.stringify(reply), /private provider failure/);
});

test('a nested answer that is still running takes nothing off the reported usage', async t => {
  let pending;
  const running = fixture(t, ({ consult }) => { pending = consult(); return response(external); });
  assert.deepEqual((await running.call()).result.usage, native(2, 3));
  await pending;
});

for (const kind of ['retired', 'foreign invocation', 'same-owner impostor', 'cancelled', 'generation changed']) {
  test(`a ${kind} owner cannot authorize a settled usage echo`, async t => {
    const value = fixture(t, async ({ consult, runtime }) => {
      const usage = structuredClone((await consult()).usage);
      const store = runtime.scope.getStore();
      if (kind === 'retired') store.state.alive = false;
      if (kind === 'foreign invocation') store.state = { ...store.state, owner: { ...store.state.owner, session_id: 'other-session' } };
      if (kind === 'same-owner impostor') store.state = { ...store.state };
      if (kind === 'cancelled') store.controller.abort();
      if (kind === 'generation changed') store.state.owner = { ...store.state.owner, process_generation: 2 };
      return response(usage);
    });
    const reply = await value.call();
    assert.equal(reply.result, undefined);
    assert.match(reply.error?.message ?? '', /unsupported_feature.*usage|not_foreground_owner|request cancelled/);
  });
}
