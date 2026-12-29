// Members that Pi added after 1.6.0, used by extensions written for a current Pi.
import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { launch } from './helper.mjs';

function fixtures(t, sources) {
  const directory = mkdtempSync(join(tmpdir(), 'octet-pi-later-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  return sources.map((source, index) => {
    const path = join(directory, `extension-${index}.js`);
    writeFileSync(path, source);
    return path;
  });
}
const said = (peer, text) => peer.wait(frame => frame.method === 'notification' && frame.params.message === text);

test('a dialog says what it waits for, as its blockedKind or Pi\'s default for it', async t => {
  const peer = launch(t, fixtures(t, [`export default pi => pi.registerCommand('ask', { async handler(args, ctx) {
    const [dialog, blockedKind] = String(args).trim().split(' ');
    const options = blockedKind ? { blockedKind } : undefined;
    try {
      const answer = dialog === 'select' ? await ctx.ui.select('Run it?', ['Allow', 'Deny'], options)
        : dialog === 'input' ? await ctx.ui.input('Name?', undefined, { timeout: 60000, ...options })
        : await ctx.ui.confirm('Run it?', 'rm -r build', { timeout: 60000, ...options });
      ctx.ui.notify(dialog + ' answered ' + answer);
    } catch (error) { ctx.ui.notify('refused ' + error.message); }
  } });`]));
  await peer.init(); await peer.start();
  const seen = new Set();
  for (const [args, kind, answer] of [
    [['select', 'permission'], 'permission', 'select answered Allow'], [['select'], 'question', 'select answered Allow'],
    [['confirm', 'question'], 'question', 'confirm answered true'], [['confirm'], 'permission', 'confirm answered true'],
    [['input', 'auth'], 'auth', 'input answered '], [['input'], 'question', 'input answered '],
  ]) {
    const asked = peer.command('ask', args);
    const open = await peer.wait(frame => frame.method === 'ui/open' && !seen.has(frame.params.surface_id)
      || frame.method === 'notification' && /^refused/.test(frame.params.message));
    assert.equal(open.params.message, undefined);
    seen.add(open.params.surface_id);
    assert.equal(open.params.blocked, kind, args.join(' '));
    await asked.response;
    peer.notify('ui/key', { surface_id: open.params.surface_id, key: 'Enter', kind: 'press', modifiers: [] });
    await said(peer, answer);
  }
  await peer.command('ask', ['select', 'waiting']).response;
  await peer.wait(frame => frame.method === 'notification' && /^refused .*blockedKind/.test(frame.params.message));
  await peer.close();
});

test('a namespace whose tools are still coming is listed for every extension until it settles', async t => {
  const peer = launch(t, fixtures(t, [`export default pi => {
    const settle = {};
    const declare = (name, id) => pi.registerPendingNamespace({ name, description: id }, new Promise((resolve, reject) => { settle[id] = { resolve, reject }; }));
    declare('docs', 'first'); declare('mail', 'mail');
    pi.registerCommand('settle', { async handler(args) {
      const [how, id] = String(args).trim().split(' ');
      if (how === 'declare') declare('docs', id); else settle[id][how](new Error('could not connect'));
    } });
  };`, `export default pi => pi.registerCommand('pending', { async handler(_args, ctx) {
    ctx.ui.notify('pending ' + pi.getPendingNamespaces().map(({ namespace }) => namespace.name + ':' + namespace.description).join(','));
  } });`]));
  await peer.init(); await peer.start();
  const step = async (args, expected) => {
    if (args) assert.ok((await peer.command('settle', args).response).result);
    assert.ok((await peer.command('pending').response).result);
    await said(peer, expected);
  };
  await step(undefined, 'pending docs:first,mail:mail');
  await step(['declare', 'second'], 'pending docs:second,mail:mail');
  // The replaced declaration no longer decides when the name settles.
  await step(['resolve', 'first'], 'pending docs:second,mail:mail');
  await step(['reject', 'mail'], 'pending docs:second');
  await step(['resolve', 'second'], 'pending ');
  await peer.close();
});
