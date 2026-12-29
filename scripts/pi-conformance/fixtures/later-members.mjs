// Members Pi added after 1.6.0: packages/coding-agent/src/core/extensions/loader.ts:455-470
// (pending namespaces), core/agent-session.ts:1617-1630 (model in the prompt options),
// modes/interactive/interactive-mode.ts:3015-3029 (blockedKind on dialogs).
import { appendFileSync } from 'node:fs';
const trace = value => appendFileSync('conformance-trace.jsonl', JSON.stringify(value) + '\n');
export default pi => {
  pi.on('before_agent_start', e => {
    const { id, name, provider } = e.systemPromptOptions.model;
    trace({ stage: 'prompt', id, named: typeof name === 'string' && name.length > 0, provider: typeof provider });
  });
  pi.registerTool({
    name: 'conformance_later', label: 'Later', description: 'Conformance tool with newer optional members',
    parameters: { type: 'object', properties: { value: { type: 'string' } }, required: ['value'] },
    directCallError: () => undefined,
    async execute(_id, { value }) { return { content: [{ type: 'text', text: 'LATER:' + value }], details: {} }; },
  });
  pi.registerCommand('conform-pending', { handler: async (_, ctx) => {
    const names = () => pi.getPendingNamespaces().map(entry => entry.namespace.name);
    let ready;
    pi.registerPendingNamespace({ name: 'conformance', description: 'Late tools' }, new Promise(resolve => { ready = resolve; }));
    const during = names();
    ready(); await new Promise(resolve => setTimeout(resolve, 20));
    trace({ stage: 'pending', during, after: names() });
    ctx.ui.notify('CONFORMANCE_PENDING');
  } });
  pi.registerCommand('conform-ask', { handler: async (_, ctx) => {
    const yes = await ctx.ui.confirm('CONFORMANCE_CONFIRM', 'Continue?', { blockedKind: 'question' });
    trace({ stage: 'confirm', yes });
    ctx.ui.notify('CONFORMANCE_ANSWERED');
  } });
  pi.registerCommand('conform-next', { handler: async (_, ctx) => {
    await pi.setModel(ctx.modelRegistry.find(ctx.model.provider, 'probe-next'));
    ctx.ui.notify('CONFORMANCE_NEXT');
  } });
};
