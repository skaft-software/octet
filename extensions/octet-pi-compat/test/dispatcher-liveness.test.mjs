import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { launch, owner } from './helper.mjs';

async function fixture(t, source) {
  const dir = await mkdtemp(join(tmpdir(), 'octet-liveness-'));
  t.after(() => rm(dir, {recursive:true, force:true}));
  const path = join(dir, 'index.ts'); await writeFile(path, source); return path;
}
const guard = peer => peer.request('hook/run', {hook:'before_tool_call', context:peer.context(), payload:{name:'read', arguments:{}, tool_call_id:'call'}});
const status = async peer => (await peer.request('status/collect', {liveness:true}).response).result.liveness;

test('dispatcher status identifies an unbounded input callback without treating user time as a hang', async t => {
  const path = await fixture(t, `export default pi => pi.on('input', async () => {
    await new Promise(resolve => setTimeout(resolve, 400)); return {action:'transform',text:'accepted'};
  });`);
  const peer = launch(t, [path], {env:{OCTET_PI_HANDLER_BUDGET_MS:'30'}});
  await peer.init(['input_transform_v1','dispatcher_liveness_v1']);
  const pending = peer.request('hook/run', {hook:'before_prompt', context:peer.context(), payload:{phase:'input',text:'original',source:'interactive'}});
  await peer.wait(frame => frame.method === 'status/contribution' && frame.params.liveness?.callbacks.some(c => c.kind === 'input'));
  const snapshot = await status(peer);
  assert.ok(snapshot.last_dispatched_at_ms > 0);
  assert.equal(snapshot.callbacks.find(c => c.kind === 'input').remaining_ms, null);
  assert.equal((await pending.response).result.input_event.text, 'accepted');
  assert.equal((await status(peer)).callbacks.length, 0);
  await peer.close();
});

test('dispatcher user prompts are unbounded and return to a bounded callback after the answer', async t => {
  const path = await fixture(t, `export default pi => pi.on('tool_call', async (_,ctx) => { await ctx.ui.confirm('Continue?','Question'); });`);
  const peer = launch(t, [path], {env:{OCTET_PI_HANDLER_BUDGET_MS:'30'}, hold:['confirmation/request']});
  await peer.init(['remote_ui','dispatcher_liveness_v1']); await peer.start();
  const pending = guard(peer), asked = await peer.wait(frame => frame.method === 'confirmation/request');
  await new Promise(resolve => setTimeout(resolve, 200));
  assert.equal((await status(peer)).callbacks.find(c => c.kind === 'tool_call').remaining_ms, null);
  peer.send({jsonrpc:'2.0',id:asked.id,result:{confirmed:true}});
  assert.equal((await pending.response).result.disposition.action, 'continue');
  await peer.close();
});

// Pi's `_beforeToolCall` rethrows a handler's error, so the tool doesn't run and
// later handlers aren't called (agent-session.ts:783-796, runner.ts:1262-1280).
test('a tool guard that throws blocks the tool and stops later guards, as in Pi', async t => {
  const path = await fixture(t, `export default pi => {
    pi.on('tool_call', () => { throw Object.assign(Error('PRIVATE callback text'), {code:-32002}); });
    pi.on('tool_call', () => ({block:true,reason:'a later guard ran'}));
  };`);
  const peer = launch(t, [path]);
  await peer.init(['dispatcher_liveness_v1']);
  for (let i=0;i<2;i++) {
    const { action, reason } = (await guard(peer).response).result.disposition;
    assert.equal(action, 'deny');
    assert.match(reason, /extension failed while checking this tool call, so the tool did not run/);
    assert.doesNotMatch(reason, /PRIVATE|later guard/);
  }
  const warnings = peer.seen.filter(frame => frame.method === 'notification');
  assert.equal(warnings.length, 1);
  assert.match(warnings[0].params.message, /tool_call hook failed, so the tool did not run/);
  assert.doesNotMatch(warnings[0].params.message, /PRIVATE/);
  await peer.close();
});

test('a tool guard that never answers blocks the tool and is never replayed', async t => {
  const path = await fixture(t, `export default pi => {
    let calls=0;
    pi.on('tool_call', async () => { if (++calls !== 1) return; await new Promise(()=>{}); });
  };`);
  const peer = launch(t, [path], {env:{OCTET_PI_HANDLER_BUDGET_MS:'60'}});
  await peer.init(['dispatcher_liveness_v1']);
  for (let i=0;i<2;i++) {
    const { action, reason } = (await guard(peer).response).result.disposition;
    assert.equal(action, 'deny', 'a guard still busy with an earlier call approves nothing');
    assert.match(reason, /extension did not finish checking this tool call in time, so the tool did not run/);
  }
  const warning = peer.seen.find(frame => frame.method === 'notification');
  assert.match(warning.params.message, /tool_call hook took over .* s, so the tool did not run/);
  assert.ok((await status(peer)).callbacks.every(c => c.interrupted));
  await peer.close();
});

test('dispatcher status says whether any extension guards tools', async t => {
  const guarded = await fixture(t, `export default pi => pi.on('tool_call', () => {});`);
  const plain = await fixture(t, `export default pi => pi.on('tool_result', () => {});`);
  for (const [path, expected] of [[guarded, true], [plain, false]]) {
    const peer = launch(t, [path]);
    await peer.init(['dispatcher_liveness_v1']);
    // The host must know before the first tool call, not after a callback ran.
    const first = await peer.wait(frame => frame.method === 'status/contribution' && frame.params.liveness);
    assert.equal(first.params.liveness.guards_tools, expected);
    assert.equal((await status(peer)).guards_tools, expected);
    await peer.close();
  }
});

test('a factory throwing during live load is failed even when it is the only factory', async t => {
  const path = await fixture(t, `export default pi => { pi.on('tool_call',()=>({block:true})); throw Error('PRIVATE factory detail'); };`);
  // Capture deliberately remains strict; live load uses the reviewed declarations.
  const peer = launch(t, [path], {metadata:{hooks:['before_tool_call'], tools:[],commands:[],shortcuts:[]}});
  const initialized = await peer.init(['dispatcher_liveness_v1']);
  assert.ok(initialized.protocol);
  assert.equal((await guard(peer).response).result.disposition.action, 'continue');
  const warning = await peer.wait(frame => frame.method === 'notification');
  assert.equal(warning.params.level, 'error');
  assert.match(warning.params.message, /skipped: failed while loading/);
  assert.ok(!warning.params.message.includes('PRIVATE'));
  await peer.close();
});

test('factory throws on load and reload leave sibling callbacks working', async t => {
  const bad = await fixture(t, `export default pi => { pi.on('tool_call',()=>({block:true,reason:'unaccepted'})); throw Error('PRIVATE factory detail'); };`);
  const good = await fixture(t, `export default pi => pi.on('tool_call',()=>({block:true,reason:'accepted sibling'}));`);
  for (let generation=0;generation<2;generation++) {
    const peer = launch(t, [bad,good], {metadata:{hooks:['before_tool_call','session_start','session_end'],tools:[],commands:[],shortcuts:[]}});
    await peer.init(['dispatcher_liveness_v1','lifecycle_events']);
    assert.equal((await guard(peer).response).result.disposition.reason, 'accepted sibling');
    const warning = await peer.wait(frame => frame.method === 'notification');
    assert.equal(warning.params.level, 'error');
    assert.match(warning.params.message, /skipped: failed while loading/);
    assert.ok(!warning.params.message.includes('PRIVATE'));
    await peer.close();
  }
});

test('completed callbacks accept later events while completion publication waits', async t => {
  const { HookBudget } = await import('../lib/handler-budget.mjs');
  let release;
  const publication = new Promise(resolve => { release = resolve; });
  t.after(() => release());
  const runtime = {
    dispatcher: { async begin() { return {}; }, finish: () => publication },
    backgroundError: error => assert.fail(error),
  };
  const store = { pending: new Set(), controller: new AbortController() };
  const entry = { label: 'stream observer' };
  let calls = 0;
  const run = () => new HookBudget(runtime, store, 'message_update').run(entry, { ...store }, () => ++calls);
  assert.deepEqual(await run(), { ran: true, value: 1 });
  // Completion telemetry is still awaiting its transport ACK, but the handler
  // itself has settled and must receive the next event without replay or loss.
  assert.deepEqual(await run(), { ran: true, value: 2 });
  assert.equal(calls, 2);
});

test('interrupted callback records cannot exhaust healthy dispatcher capacity', async () => {
  const { Dispatcher } = await import('../lib/dispatcher.mjs');
  const dispatcher = new Dispatcher({initialized:false, events:new Map()});
  for (let id=0;id<128;id++) {
    const callback = await dispatcher.begin({id, controller:new AbortController()}, 'tool_call', 'failed.mjs', 1);
    await dispatcher.interrupt(callback);
  }
  const healthy = await dispatcher.begin({id:129, controller:new AbortController()}, 'tool_call', 'healthy.mjs', 1000);
  assert.equal(dispatcher.callbacks.size, 128);
  assert.ok(dispatcher.snapshot().callbacks.some(callback => callback.extension === 'healthy.mjs'));
  await dispatcher.finish(healthy);
});

test('200 cancelled never-settling inputs leave capacity for a healthy input', async t => {
  const path = await fixture(t, `export default pi => {
    let calls=0;
    pi.on('input', async event => {
      calls++;
      if (event.text === 'healthy') return {action:'transform',text:'accepted:'+calls};
      await new Promise(()=>{});
    });
  };`);
  const peer = launch(t, [path]);
  await peer.init(['input_transform_v1','dispatcher_liveness_v1']);
  for (let index=0;index<200;index++) {
    const pending = peer.request('hook/run', {hook:'before_prompt', context:peer.context(),
      payload:{phase:'input',text:'cancel me',source:'interactive'}});
    // Cancel only after the unbudgeted callback has actually started.
    const entered = await Promise.race([
      peer.wait(frame => frame.method === 'status/contribution'
        && frame.params.liveness?.callbacks.some(c => c.request_id === pending.id)),
      pending.response,
    ]);
    assert.equal(entered.method, 'status/contribution', `input ${index} must reach its callback`);
    peer.notify('$/cancelRequest', {id:pending.id});
    assert.equal((await pending.response).error?.code, -32800);
  }
  const healthy = await peer.request('hook/run', {hook:'before_prompt', context:peer.context(),
    payload:{phase:'input',text:'healthy',source:'interactive'}}).response;
  assert.equal(healthy.result.input_event.text, 'accepted:201', 'cancelled callbacks are never replayed');
  const snapshot = await status(peer);
  assert.ok(snapshot.callbacks.length <= 128);
  assert.ok(snapshot.callbacks.every(callback => callback.interrupted));
  await peer.close();
});

for (const member of ['block', 'reason']) test(`a looping tool guard ${member} getter retains bounded native supervision`, async t => {
  const path = await fixture(t, `export default pi => pi.on('tool_call', () => ({
    block: true, get ${member}() { process.stderr.write('getter entered\\n'); while (true) {} }
  }));`);
  const peer = launch(t, [path], {env:{OCTET_PI_HANDLER_BUDGET_MS:'30'}});
  await peer.init(['dispatcher_liveness_v1']);
  guard(peer).response.catch(() => {}); // retirement rejects the synthetic host waiter
  // The synthetic peer cannot preempt synchronous JS itself. Model the native
  // supervisor's last published record, then retire only this process.
  await peer.waitStderr(/getter entered/);
  await new Promise(resolve => setTimeout(resolve, 100));
  const records = peer.seen.filter(frame => frame.method === 'status/contribution' && frame.params.liveness);
  const callback = records.at(-1).params.liveness.callbacks.find(callback => callback.kind === 'tool_call');
  assert.ok(callback, 'native supervisor must retain the callback until consumption completes');
  assert.ok(Number.isFinite(callback.remaining_ms));
  assert.equal(callback.extension, path);
  peer.child.kill('SIGKILL');
});
