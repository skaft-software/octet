import { contextBytes, contextItems } from './context-limits.mjs';
// Pi context ordering/custom-message conversion follows pinned Pi 1.0
// cd32f7725fdbddbaecdff5b1e68491563394e0ca (runner.ts/messages.ts), MIT LICENSE.pi.
// Canonical request projection only: never mutate tools, routing or the Session.
import { bounded, facade, fields, invalid, isHostError, ownerKey, plainJSON, strict, unsupported } from './errors.mjs';
import { createContext } from './api.mjs';
import { prepareToolLoadout } from './tools.mjs';
import { HookBudget } from './handler-budget.mjs';

const apis = { open_ai_responses: 'openai-responses', open_ai_chat: 'openai-completions', anthropic_messages: 'anthropic-messages', bedrock_converse: 'bedrock-converse-stream', google_generative_ai: 'google-generative-ai', mistral_conversations: 'mistral-conversations', pi_messages: 'pi-messages' };
const protocols = Object.fromEntries(Object.entries(apis).map(([key, value]) => [value, key]));
const text = value => bounded(value, 'context text', contextBytes(), { controls: true });
function array(value, label) {
  if (!Array.isArray(value) || value.length > contextItems()) invalid(`${label} must be a bounded array`);
  for (let i = 0; i < value.length; i++) if (!Object.hasOwn(value, i)) invalid(`${label} must not be sparse`);
  for (const key of Reflect.ownKeys(value)) if (key !== 'length' && !(typeof key === 'string' && /^(0|[1-9][0-9]*)$/.test(key) && Number(key) < value.length)) invalid(`${label} has extra properties`);
  return value;
}
function record(value, keys, label) {
  fields(value, keys, label);
  if (![Object.prototype, null].includes(Object.getPrototypeOf(value))) invalid(`${label} must be plain`);
  for (const key of Reflect.ownKeys(value)) if (typeof key !== 'string' || !keys.includes(key) || !Object.getOwnPropertyDescriptor(value, key).enumerable) unsupported(`${label} field ${String(key)}`);
  return value;
}
function variant(value, label) {
  if (!value || typeof value !== 'object' || Array.isArray(value) || Object.keys(value).length !== 1) invalid(label);
  return Object.entries(value)[0];
}
const name = value => bounded(value, 'context name', 256);

// Pi 1.0.2 ImageContent can represent inline images only. URL/provider references,
// detail hints and audio need a native replay binding, not an invented Pi field.
function imageData(value) {
  const data = bounded(value, 'context image data', contextBytes());
  if (!/^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/.test(data)
      || Buffer.from(data, 'base64').toString('base64') !== data) invalid('context image base64');
  return data;
}
function imageType(value) {
  const mime = bounded(value, 'context image MIME type', 256);
  if (!/^image\/[a-zA-Z0-9!#$&^_.+\-]+$/.test(mime)) invalid('context image MIME type');
  return mime;
}
function mediaToPi(media) {
  const [kind, value] = variant(media, 'canonical media');
  if (kind !== 'Image') unsupported(`context media ${kind}`, 'Pi 1.0.2 has no audio content type');
  record(value, ['source', 'media_type', 'detail'], 'canonical image');
  if (value.detail != null) unsupported('context image detail', 'Pi ImageContent has no detail hint');
  const [source, data] = variant(value.source, 'canonical image source');
  if (source !== 'Inline') unsupported(`context image source ${source}`, 'Pi ImageContent requires inline bytes');
  if (value.media_type == null) unsupported('context image without MIME type', 'cannot invent image format');
  return { type: 'image', data: imageData(data), mimeType: imageType(value.media_type) };
}
function contentToPi(part, label) {
  const [kind, value] = variant(part, label);
  if (kind === 'Text') return { type: 'text', text: text(value) };
  if (kind === 'Media') return mediaToPi(value);
  unsupported(`${label} ${kind}`, 'no lossless Pi content binding');
}

// Ephemeral structural provenance, never visible Pi fields or Session IDs.
// Keep a native mixed user/tool batch intact when retained messages are sent
// back after an unrelated context edit. Copies/new messages use Pi's ordinary
// one-message conversion; they cannot claim the original native boundary.
const projectionOrigins = new WeakMap();

// Isolate each handler, including detached timeouts, from the last accepted
// context. Carry native replay provenance to the clones rather than letting a
// failed callback mutate the next handler's input or opaque native history.
function copyContext(messages) {
  return messages.map(message => {
    const copy = structuredClone({ ...message });
    const origin = projectionOrigins.get(message);
    const isolated = message.role === 'system' ? strict(copy, 'system message') : copy;
    if (origin) projectionOrigins.set(isolated, origin);
    return isolated;
  });
}

export function canonicalToPi(messages, calls = new Map(), { observation = false, replay = false, request = false } = {}) {
  const output = [];
  for (const message of array(messages, 'canonical messages')) {
    const start = output.length;
    const [role, body] = variant(message, 'canonical message');
    if (role === 'Assistant') {
      record(body, ['content', 'model', 'protocol'], 'canonical assistant');
      const api = body.protocol === 'extension_stream' ? 'extension-stream' : apis[body.protocol];
      if (!api) unsupported(`context protocol ${body.protocol}`);
      const content = array(body.content, 'assistant content').map(part => {
        const [kind, value] = variant(part, 'assistant part');
        if (kind === 'Text') return { type: 'text', text: text(value) };
        if (kind === 'ToolCall') {
          record(value, ['id', 'name', 'arguments_json', 'async', 'argument_error'], 'canonical tool call');
          // Read-only lifecycle observations do not control native scheduling.
          // Context rewrites still require its lossless replay provenance.
          if ((!observation && value.async) || value.argument_error != null) unsupported('context tool call scheduling/argument metadata');
          const id = name(value.id), tool = name(value.name), args = JSON.parse(value.arguments_json);
          if (!args || typeof args !== 'object' || Array.isArray(args)) invalid('tool arguments object');
          calls.set(id, tool); return { type: 'toolCall', id, name: tool, arguments: args };
        }
        if (kind === 'Reasoning') {
          record(value, ['text', 'state'], 'canonical reasoning');
          // A read-only observer (a Pi tool-call guard, a status extension) needs
          // the visible reasoning, never the provider's opaque continuation. When
          // history contains a message produced by a different model or protocol,
          // that continuation cannot be represented losslessly — dropping the
          // signature keeps the observation working. Replay and projection stay
          // strict: they must never alter provider continuation state.
          const observedOnly = observation && !replay;
          const observedThinking = () => ({ type: 'thinking', thinking: value.text === null ? '' : text(value.text) });
          // Context projection may retain native state through unchanged provenance;
          // ordinary Pi-to-native conversion cannot invent opaque continuations.
          const observedState = (observation || replay) && value.state != null ? variant(record(value.state, ['protocol', 'model', 'kind'], 'context opaque reasoning').kind, 'reasoning state kind') : null;
          if ((observation || replay) && observedState?.[0] === 'OpenAiReasoning') {
            if (replay && (body.protocol !== 'open_ai_responses' || value.state.protocol !== body.protocol || value.state.model !== body.model)) unsupported('context opaque reasoning continuation', 'signature producer must match the assistant');
            if (observedOnly && (body.protocol !== 'open_ai_responses' || value.state.protocol !== body.protocol || value.state.model !== body.model)) return observedThinking();
            // Read-only observation: Pi 1.0.2's Responses provider keeps the
            // summary text (or "") and stores the reasoning item as signature.
            // Native optional IDs stay absent, never invented or coerced to text.
            const item = record(observedState[1], ['item_id', 'encrypted_content'], 'OpenAI reasoning state');
            const summary = value.text === null ? [] : [{ type: 'summary_text', text: text(value.text) }];
            return { type: 'thinking', thinking: value.text === null ? '' : text(value.text),
              thinkingSignature: JSON.stringify({ type: 'reasoning', ...(item.item_id == null ? {} : { id: text(item.item_id) }), ...(item.encrypted_content == null ? {} : { encrypted_content: text(item.encrypted_content) }), summary }) };
          }
          if ((observation || replay) && observedState?.[0] === 'AnthropicRedacted' && body.protocol === 'anthropic_messages') {
            if (value.state.protocol !== body.protocol || value.state.model !== body.model) {
              if (observedOnly) return observedThinking();
              unsupported('context opaque reasoning continuation', 'signature producer must match the assistant');
            }
            const item = record(observedState[1], ['data'], 'Anthropic redacted reasoning state');
            // Pi 1.0.2 displays this marker, with opaque data kept as a redacted
            // signature, not ordinary signed thinking. Only unchanged native
            // context provenance authorizes its replay.
            return { type: 'thinking', thinking: '[Reasoning redacted]', thinkingSignature: text(item.data), redacted: true };
          }
          if (value.text === null) {
            if (observedOnly) return observedThinking();
            unsupported('context absent reasoning text', 'cannot replace absent text with an invented empty string');
          }
          const thinking = { type: 'thinking', thinking: text(value.text) };
          if (value.state != null) {
            const state = record(value.state, ['protocol', 'model', 'kind'], 'context opaque reasoning');
            if (!['anthropic_messages', 'bedrock_converse'].includes(body.protocol)
                || state.protocol !== body.protocol || state.model !== body.model) {
              if (observedOnly) return observedThinking();
              unsupported('context opaque reasoning continuation', 'signature producer must match the assistant');
            }
            const [kind, signature] = variant(state.kind, 'reasoning state kind');
            if (kind !== 'AnthropicSignature') {
              if (observedOnly) return observedThinking();
              unsupported('context opaque reasoning continuation', 'no lossless Pi signature binding for this state');
            }
            record(signature, ['signature'], 'reasoning signature');
            thinking.thinkingSignature = text(signature.signature);
          }
          return thinking;
        }
        unsupported(`context assistant part ${kind}`, 'no lossless Pi content binding');
      });
      // Canonical messages carry neither timestamps nor provider usage. Do not
      // fabricate those facts or assign the current route to historical output.
      output.push({ role: 'assistant', model: name(body.model), api, content });
    } else if (role === 'User') {
      record(body, ['content'], 'canonical user');
      let content = [];
      const flush = () => { if (content.length) { output.push({ role: 'user', content }); content = []; } };
      // Pi 1.0.2 keeps the image blocks of a tool result inside its
      // ToolResultMessage and only its providers split them onto the wire.
      // Octet's chat-completions lowering commits those blocks as
      // protocol-adjacent media beside the result, which is the same Pi
      // message. Provider-context replay keeps the adjacent user message its
      // codec lowers, because that is the request the provider receives.
      const inlineToolMedia = !replay;
      const bodyParts = array(body.content, 'user content');
      for (let index = 0; index < bodyParts.length; index++) {
        const [kind, value] = variant(bodyParts[index], 'user part');
        if (kind === 'Text' || kind === 'Media') content.push(contentToPi(bodyParts[index], 'context user part'));
        else if (kind === 'ToolResult') {
          flush(); record(value, ['tool_call_id', 'content', 'is_error', 'added_tool_names', 'tool_name'], 'canonical tool result');
          // Read-only observations report result content, not native registry changes.
          // A provider request carries the added tools' schemas in its own tool list
          // (octet-agent turn_loop.rs rebuilds it per tool revision), and Pi's context
          // has no announcement field, so the request drops it. Context rewrites still
          // cannot replay or discard that host-owned metadata.
          if (!observation && !request && value.added_tool_names != null) unsupported('context tool registry metadata');
          const id = name(value.tool_call_id), toolName = calls.get(id);
          if (!toolName) invalid('canonical tool result has no preceding call');
          if (typeof value.is_error !== 'boolean') invalid('tool result error flag');
          const parts = array(value.content, 'tool result content').map(part => contentToPi(part, 'context tool result part'));
          if (inlineToolMedia) {
            let adjacent = index + 1;
            for (; adjacent < bodyParts.length && variant(bodyParts[adjacent], 'user part')[0] === 'Media'; adjacent++) {
              parts.push(contentToPi(bodyParts[adjacent], 'context tool result part'));
            }
            index = adjacent - 1;
          }
          output.push({ role: 'toolResult', toolCallId: id, toolName, content: parts, isError: value.is_error });
        } else unsupported(`context user part ${kind}`, 'no lossless Pi content binding');
      }
      flush();
      if (!body.content.length) output.push({ role: 'user', content: [] });
    } else unsupported(`canonical context role ${role}`);
    const projected = output.slice(start);
    const origin = { replay, canonical: plainJSON(message, 'canonical source message', contextBytes()), projected: JSON.stringify(projected), count: projected.length };
    // An observation may omit an unrepresentable signature. Never let its
    // unchanged visible projection restore that hidden state on conversion.
    if (!observation || replay) projected.forEach((item, index) => projectionOrigins.set(item, { origin, index }));
  }
  return output;
}

function userParts(content) {
  if (typeof content === 'string') return [{ Text: text(content) }];
  return array(content, 'Pi user content').map(part => {
    if (part?.type === 'image') {
      record(part, ['type', 'data', 'mimeType'], 'Pi image part');
      return { Media: { Image: { source: { Inline: imageData(part.data) }, media_type: imageType(part.mimeType), detail: null } } };
    }
    record(part, ['type', 'text'], 'Pi text part');
    if (part.type !== 'text') unsupported(`context Pi content ${part.type}`);
    return { Text: text(part.text) };
  });
}
function piMessageToCanonical(message) {
  const output = [];
  if (message?.role === 'user' || message?.role === 'custom') {
    record(message, message.role === 'custom' ? ['role', 'content', 'customType', 'display', 'details', 'timestamp'] : ['role', 'content', 'timestamp'], 'Pi user/custom message');
    // Pi's real convertToLlm intentionally projects custom messages as users;
    // display/details/customType are transcript metadata, not provider roles.
    output.push({ User: { content: userParts(message.content) } });
  } else if (message?.role === 'assistant') {
    record(message, ['role', 'content', 'model', 'api', 'provider', 'timestamp', 'usage', 'stopReason', 'errorMessage'], 'Pi assistant message');
    const protocol = protocols[message.api]; if (!protocol) unsupported(`Pi context API ${message.api}`);
    const content = array(message.content, 'Pi assistant content').map(part => {
      if (part?.type === 'text') { record(part, ['type', 'text'], 'Pi text part'); return { Text: text(part.text) }; }
      if (part?.type === 'thinking') {
        record(part, ['type', 'thinking', 'thinkingSignature'], 'Pi thinking part');
        let state = null;
        if (Object.hasOwn(part, 'thinkingSignature')) {
          if (!['anthropic_messages', 'bedrock_converse'].includes(protocol)) unsupported('Pi opaque reasoning signature', 'no lossless native signature binding for this API');
          state = { protocol, model: name(message.model), kind: { AnthropicSignature: { signature: text(part.thinkingSignature) } } };
        }
        return { Reasoning: { text: text(part.thinking), state } };
      }
      if (part?.type === 'toolCall') {
        record(part, ['type', 'id', 'name', 'arguments'], 'Pi tool call');
        const args = plainJSON(part.arguments, 'tool arguments', 262144);
        if (!args || typeof args !== 'object' || Array.isArray(args)) invalid('tool arguments object');
        return { ToolCall: { id: name(part.id), name: name(part.name), arguments_json: JSON.stringify(args) } };
      }
      unsupported(`Pi assistant content ${part?.type}`);
    });
    output.push({ Assistant: { content, model: name(message.model), protocol } });
  } else if (message?.role === 'toolResult') {
    record(message, ['role', 'toolCallId', 'toolName', 'content', 'details', 'isError', 'timestamp'], 'Pi tool result');
    if (typeof message.isError !== 'boolean') invalid('Pi tool result error flag');
    output.push({ User: { content: [{ ToolResult: { tool_call_id: name(message.toolCallId), content: userParts(message.content), is_error: message.isError } }] } });
  } else unsupported(`Pi context role ${message?.role}`, 'canonical provider role has no faithful binding');
  return output[0];
}

// JSON equality is insufficient: symbols, nonenumerable members, accessors and
// undefined can be hidden by serialization. Inspect data descriptors against the
// frozen projection before replaying the authoritative native source.
function unchangedProjection(value, expected) {
  if (expected === null || typeof expected !== 'object') return Object.is(value, expected);
  if (value === null || typeof value !== 'object' || Array.isArray(value) !== Array.isArray(expected)) return false;
  if (!Array.isArray(value) && ![Object.prototype, null].includes(Object.getPrototypeOf(value))) return false;
  const keys = Reflect.ownKeys(value);
  if (keys.length !== Reflect.ownKeys(expected).length) return false;
  return keys.every(key => {
    if (typeof key !== 'string' || !Object.hasOwn(expected, key)) return false;
    const descriptor = Object.getOwnPropertyDescriptor(value, key);
    return Object.hasOwn(descriptor, 'value')
      && descriptor.enumerable === Object.getOwnPropertyDescriptor(expected, key).enumerable
      && unchangedProjection(descriptor.value, expected[key]);
  });
}

export function piToCanonical(messages) {
  array(messages, 'Pi messages');
  const restored = [];
  for (let index = 0; index < messages.length; index++) {
    const source = projectionOrigins.get(messages[index]);
    if (source?.index === 0) {
      const group = messages.slice(index, index + source.origin.count);
      if (group.length === source.origin.count && group.every((item, offset) => {
        const next = projectionOrigins.get(item);
        return next?.origin === source.origin && next.index === offset;
      }) && unchangedProjection(group, JSON.parse(source.origin.projected))) {
        // Lifecycle observations confer no replay authority. Context projections
        // can retain unchanged opaque native parts, never invent or edit them.
        if (!source.origin.replay) group.forEach(piMessageToCanonical);
        restored.push(source.origin.canonical); index += group.length - 1; continue;
      }
    }
    const nativeContent = source?.origin.canonical.Assistant?.content;
    if (nativeContent?.some(part => part.Reasoning?.state?.kind?.OpenAiReasoning || part.Reasoning?.state?.kind?.AnthropicRedacted)) {
      unsupported('context opaque reasoning mutation', 'opaque native messages require unchanged projection provenance');
    }
    restored.push(piMessageToCanonical(messages[index]));
  }
  return plainJSON(restored, 'canonical context projection', contextBytes());
}

export async function cancellable(work, signal) {
  signal.throwIfAborted(); let abort;
  try { return await Promise.race([work, new Promise((_, reject) => {
    abort = () => reject(signal.reason); signal.addEventListener('abort', abort, { once: true });
  })]); } finally { signal.removeEventListener('abort', abort); }
}
export async function projectContext(runtime, params, store) {
  runtime.require('session_entries');
  if (!runtime.metadata().hooks.includes('provider_context')) invalid('unknown hook provider_context');
  ownerKey(params.context?.resource_owner);
  record(params.payload, ['request', 'preparation'], 'provider context payload');
  const { request, preparation } = params.payload;
  record(preparation, ['resource_owner', 'session_id', 'head', 'tool_generation'], 'context preparation');
  if (preparation.resource_owner !== params.context.resource_owner.session_id || typeof preparation.session_id !== 'string' || !Number.isSafeInteger(preparation.tool_generation) || preparation.tool_generation < 0) invalid('context preparation identity');
  if (!name(preparation.session_id) || params.context.host?.session_id !== undefined && params.context.host.session_id !== preparation.session_id) invalid('context preparation session id');
  if (preparation.head !== null && !name(preparation.head)) invalid('context preparation head');
  runtime.bind(params, store, { requireLeaf: 'provider_context', preparationHead: preparation.head });
  store.providerContext = true;
  // Keep each live session's bounded ledger aligned with registered context
  // factories when registrations change.
  const seen = store.state.contextFailureNotices;
  if (seen?.size) {
    const active = new Set(['context', 'context_with_system'].flatMap(event =>
      (runtime.events.get(event) || []).map(entry => runtime.config.extensions[entry.factory])));
    for (const path of seen) if (!active.has(path)) seen.delete(path);
  }
  const signal = store.controller.signal;
  const live = () => { signal.throwIfAborted(); runtime.assertSessionOwner(store); };
  return runtime.queued(store, async () => {
    live();
    const tools = prepareToolLoadout(runtime, store, request.tools);
    if (!runtime.events.get('context')?.length && !runtime.events.get('context_with_system')?.length) return { disposition: { action: 'continue' }, context: [], notifications: [], ...(tools ? { provider_context: { messages: request.messages, system: request.system ?? null, tools } } : {}) };
    let system = request.system === null || request.system === undefined ? null : text(request.system);
    const originalSystem = system;
    store.state.host.system_prompt = system ?? '';
    store.state.host.session_id = preparation.session_id;
    let messages = canonicalToPi(request.messages, new Map(), { replay: true });
    const original = JSON.stringify(messages);
    // Snapshot handlers just once, retaining registration/factory order. Pi's
    // context event hides system messages, retaining the real native system.
    const contextBudget = new HookBudget(runtime, store, 'context');
    for (const entry of [...runtime.events.get('context') || []]) {
      live(); const child = { ...store, factory: entry.factory }, visible = copyContext(messages);
      try {
        const run = await contextBudget.run(entry, child, () => runtime.scope.run(child, () => entry.handler(
          facade({ type: 'context', messages: visible }, 'context event'), createContext(runtime, child))));
        if (store.errors.length) throw store.errors[0];
        if (!run.ran) continue; // a stalled context callback leaves the messages as they are
        live();
        let candidate = visible;
        if (run.value !== undefined) {
          record(run.value, ['messages'], 'context result');
          const replacement = run.value.messages;
          if (replacement !== undefined) candidate = array(replacement, 'context result messages');
        }
        // Pi packages/coding-agent/src/core/extensions/runner.ts:1311-1332
        // catches per-handler processing too. Publish only a fully valid candidate.
        piToCanonical(candidate);
        messages = candidate;
      }
      catch (error) {
        // A numeric callback code alone is not native authority.
        live(); if (isHostError(error) && (error.code === -32800 || error.code === -32002) || store.errors.includes(error)) throw error;
        runtime.reportCallbackError('context', entry.factory, error, store.state);
      }
    }
    contextBudget.finish();
    if (runtime.events.has('context_with_system')) {
      const tools = array(request.tools || [], 'context tools').map(tool => {
        record(tool, ['name', 'description', 'parameters', 'async', 'constrained_sampling'], 'canonical context tool');
        if (tool.async) unsupported('context async tool declarations', 'Pi Tool has no scheduling field');
        return { name: name(tool.name), description: text(tool.description), parameters: plainJSON(tool.parameters, 'context tool schema', 262144),
          ...(tool.constrained_sampling == null ? {} : { constrainedSampling: plainJSON(tool.constrained_sampling, 'constrained sampling') }) };
      });
      const originalTools = JSON.stringify(tools);
      let full = [strict({ role: 'system', content: system ?? '', toolsAdded: tools, sections: undefined, toolsRemoved: undefined }, 'system message'), ...messages];
      // Pi packages/coding-agent/src/core/extensions/runner.ts:1305-1365
      // runs both phases sequentially. Carry the complete elapsed accounting,
      // including excluded user time, within this same host request/deadline.
      const fullBudget = new HookBudget(runtime, store, 'context_with_system', contextBudget);
      for (const entry of [...runtime.events.get('context_with_system') || []]) {
        live(); const child = { ...store, factory: entry.factory }, visible = copyContext(full);
        let result;
        try {
          const run = await fullBudget.run(entry, child, () => runtime.scope.run(child, () => entry.handler(
            facade({ type: 'context_with_system', messages: visible }, 'context_with_system event'), createContext(runtime, child))));
          if (store.errors.length) throw store.errors[0];
          if (!run.ran) continue;
          result = run.value;
        }
        catch (error) {
          // Pi packages/coding-agent/src/core/extensions/runner.ts:1338-1360
          // also isolates the full-context phase without trusting callback codes.
          live(); if (isHostError(error) && (error.code === -32800 || error.code === -32002) || store.errors.includes(error)) throw error;
          runtime.reportCallbackError('context_with_system', entry.factory, error, store.state);
          continue;
        }
        live();
        // Pi runner.ts:1337-1360 reports per-handler failures and continues.
        // Validate the complete candidate before publishing any of its fields.
        try {
          let candidate, candidateSystem = system;
          if (result !== undefined) { record(result, ['messages'], 'context_with_system result'); candidate = result.messages != null ? array(result.messages, 'context_with_system messages') : visible; }
          else candidate = visible;
          const leading = candidate[0]?.role === 'system' ? candidate[0] : undefined;
          if (!leading && originalTools !== '[]') unsupported('context_with_system removed tool declarations', 'native preparation cannot replace the advertised tool snapshot');
          if (leading) {
            record(leading, ['role', 'content', 'toolsAdded', 'sections', 'toolsRemoved', 'timestamp'], 'system message');
            if (JSON.stringify(leading.toolsAdded ?? []) !== originalTools || leading.toolsRemoved?.length) unsupported('context_with_system tool changes', 'native preparation cannot replace the advertised tool snapshot');
            const content = typeof leading.content === 'string' ? text(leading.content) : array(leading.content, 'system content').map(part => {
              record(part, ['type', 'text'], 'system text part'); if (part.type !== 'text') invalid('system content must be text'); return text(part.text);
            }).join('\n');
            const sections = leading.sections ?? {}; if (!sections || typeof sections !== 'object' || Array.isArray(sections)) invalid('system sections');
            candidateSystem = [content, ...Object.values(sections).filter(value => value !== null).map(text)].filter(value => value.length).join('\n\n');
          } else {
            candidateSystem = null;
            runtime.backgroundError(new Error('context_with_system handler removed the leading system message'));
          }
          const candidateMessages = leading ? candidate.slice(1) : candidate;
          if (candidateMessages.some(message => message.role === 'system')) unsupported('context_with_system later system messages', 'native canonical messages cannot represent mid-transcript system changes');
          piToCanonical(candidateMessages);
          full = candidate; messages = candidateMessages; system = candidateSystem;
        } catch (error) {
          live(); if (store.errors.includes(error)) throw error;
          runtime.reportCallbackError('context_with_system', entry.factory, error, store.state);
        }
      }
      fullBudget.finish();
    }
    await cancellable(runtime.flush(store), signal); live();
    return { disposition: { action: 'continue' }, context: [], notifications: [],
      ...(JSON.stringify(messages) === original && system === originalSystem && tools === undefined ? {} : { provider_context: { messages: piToCanonical(messages), system, ...(tools === undefined ? {} : { tools }) } }) };
  }, { holdOnCancel: true });
}
