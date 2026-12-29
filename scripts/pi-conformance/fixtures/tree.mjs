// Pi packages/coding-agent/src/core/agent-session.ts:4248-4430: a selected user message leaves the context,
// so it is summarized with its branch and its parent is the common ancestor.
import { appendFileSync } from 'node:fs';
const trace = value => appendFileSync('conformance-trace.jsonl', JSON.stringify(value) + '\n');
const text = entry => { const c = entry.message?.content; return typeof c === 'string' ? c : (c ?? []).map(part => part.text ?? '').join(''); };
export default pi => {
  pi.on('session_before_tree', ({ preparation: p }) => {
    const target = p.entriesToSummarize.find(entry => entry.id === p.targetId);
    trace({ stage: 'before', target: target ? text(target) : null, ancestorIsParent: target ? p.commonAncestorId === target.parentId : null,
      users: p.entriesToSummarize.filter(entry => entry.message?.role === 'user').map(text) });
  });
};
