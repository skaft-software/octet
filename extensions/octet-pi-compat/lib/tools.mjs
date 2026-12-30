import { createHash } from 'node:crypto';
import { constants, lstatSync, openSync, fstatSync, readSync, closeSync, unlinkSync } from 'node:fs';
import { lstat, open, unlink } from 'node:fs/promises';
import { isAbsolute, join } from 'node:path';
import { bounded, fields, invalid, plainJSON, unsupported } from './errors.mjs';
import { reportedToolUsage } from './model-registry-stream.mjs';

export const BUILTIN_TOOL_NAMES = Object.freeze(['read', 'edit', 'write', 'bash', 'powershell']);
const builtinToolNames = new Set(BUILTIN_TOOL_NAMES);

const schemaKeywords = new Set(['$schema', '$id', '$ref', '$defs', 'definitions', '$anchor', '$dynamicAnchor', '$dynamicRef',
  '$recursiveAnchor', '$recursiveRef', '$vocabulary', '$comment', 'title', 'description', 'default', 'examples', 'type', 'properties', 'required',
  'additionalProperties', 'patternProperties', 'propertyNames', 'dependencies', 'dependentRequired', 'dependentSchemas',
  'unevaluatedProperties', 'items', 'additionalItems', 'prefixItems', 'contains', 'minContains', 'maxContains', 'unevaluatedItems',
  'enum', 'const', 'allOf', 'anyOf', 'oneOf', 'not', 'if', 'then', 'else', 'minimum', 'maximum', 'exclusiveMinimum',
  'exclusiveMaximum', 'multipleOf', 'minLength', 'maxLength', 'minItems', 'maxItems', 'uniqueItems', 'minProperties',
  'maxProperties', 'pattern', 'format', 'deprecated', 'readOnly', 'writeOnly', 'contentEncoding', 'contentMediaType', 'contentSchema']);

// Same bounds as the host's schema check (depth 32, 4096 schema nodes); the
// separate work bound only stops pathological keyword/list sizes.
function validateSchemaProfile(schema, tool, path = 'parameters', depth = 0, budget = { nodes: 4096, work: 65536 }) {
  if (depth > 32 || --budget.nodes < 0) invalid(`tool ${tool} schema depth or work limit`);
  if (typeof schema === 'boolean') return;
  if (!schema || typeof schema !== 'object' || Array.isArray(schema)) invalid(`tool ${tool} ${path} must be a schema object or boolean`);
  const visit = (child, suffix) => validateSchemaProfile(child, tool, `${path}.${suffix}`, depth + 1, budget);
  const strings = value => {
    if (!Array.isArray(value) || value.length > budget.work || new Set(value).size !== value.length) invalid(`tool ${tool} ${path} requires distinct strings`);
    for (const name of value) if (--budget.work < 0 || typeof name !== 'string') invalid(`tool ${tool} ${path} dependency or schema work limit`);
  };
  const constant = value => plainJSON(value, `tool ${tool} schema constant`, 65536);
  const pattern = value => {
    if (typeof value !== 'string' || Buffer.byteLength(value) > 1024) invalid(`tool ${tool} ${path}.pattern`);
    try { new RegExp(value, 'u'); } catch { invalid(`tool ${tool} ${path}.pattern syntax`); }
  };
  // Validate the same document toolWire sends: JSON omits undefined object
  // members (e.g. TypeBox-style `required: undefined`), so they are absent.
  // Undefined array entries are still rejected by the checks below.
  for (const [key, value] of Object.entries(schema)) {
    if (value === undefined) continue;
    if (--budget.work < 0) invalid(`tool ${tool} schema work limit`);
    if (!schemaKeywords.has(key)) unsupported(`tool ${tool} ${path}.${key}`, 'JSON Schema keyword is not supported');
    if (key === 'pattern') pattern(value);
    if (['deprecated', 'readOnly', 'writeOnly', '$recursiveAnchor', 'uniqueItems'].includes(key) && typeof value !== 'boolean') invalid(`tool ${tool} ${path}.${key} must be boolean`);
    if (['$schema', '$id', '$ref', '$anchor', '$dynamicAnchor', '$dynamicRef', '$recursiveRef', '$comment', 'title', 'description', 'format', 'contentEncoding', 'contentMediaType'].includes(key) && typeof value !== 'string') invalid(`tool ${tool} ${path}.${key} must be string`);
    if (key === '$vocabulary' && (!value || typeof value !== 'object' || Array.isArray(value) || Object.values(value).some(child => typeof child !== 'boolean'))) invalid(`tool ${tool} ${path}.${key}`);
    if (key === 'type' && !(typeof value === 'string' ? [value] : Array.isArray(value) && value.length ? value : [null]).every(name => ['null', 'boolean', 'object', 'array', 'number', 'integer', 'string'].includes(name))) invalid(`tool ${tool} ${path}.type`);
    if (['minimum', 'maximum', 'exclusiveMinimum', 'exclusiveMaximum', 'multipleOf'].includes(key) && (!Number.isFinite(value) || key === 'multipleOf' && value <= 0)) invalid(`tool ${tool} ${path}.${key}`);
    if (['minLength', 'maxLength', 'minItems', 'maxItems', 'minProperties', 'maxProperties', 'minContains', 'maxContains'].includes(key) && (!Number.isInteger(value) || value < 0)) invalid(`tool ${tool} ${path}.${key}`);
    if (key === 'required') strings(value);
    if (key === 'dependentRequired') {
      if (!value || typeof value !== 'object' || Array.isArray(value)) invalid(`tool ${tool} ${path}.${key}`);
      for (const child of Object.values(value)) strings(child);
    }
    if (['const', 'default', 'examples'].includes(key)) constant(value);
    if (key === 'enum') {
      if (!Array.isArray(value) || !value.length) invalid(`tool ${tool} ${path}.enum`);
      for (const child of value) { if (--budget.work < 0) invalid(`tool ${tool} schema work limit`); constant(child); }
    }
    if (['properties', 'patternProperties', '$defs', 'definitions', 'dependentSchemas', 'dependencies'].includes(key)) {
      if (!value || typeof value !== 'object' || Array.isArray(value)) invalid(`tool ${tool} ${path}.${key}`);
      for (const [name, child] of Object.entries(value)) {
        if (child === undefined) continue;
        if (key === 'patternProperties') pattern(name);
        if (key === 'dependencies' && Array.isArray(child)) { strings(child); continue; }
        visit(child, `${key}.${name}`);
      }
    } else if (['items', 'additionalItems', 'additionalProperties', 'unevaluatedProperties', 'unevaluatedItems', 'propertyNames', 'contains', 'not', 'if', 'then', 'else', 'contentSchema'].includes(key)) {
      if (key === 'items' && Array.isArray(value)) value.forEach((child, index) => visit(child, `${key}[${index}]`));
      else visit(value, key);
    } else if (['allOf', 'anyOf', 'oneOf', 'prefixItems'].includes(key)) {
      if (!Array.isArray(value) || !value.length) invalid(`tool ${tool} ${path}.${key}`);
      value.forEach((child, index) => visit(child, `${key}[${index}]`));
    }
  }
}

// Public Pi names end at this boundary; the Rust wire stays canonical.
export function validateTool(tool) {
  fields(tool, ['name', 'label', 'description', 'parameters', 'execute', 'promptSnippet', 'promptGuidelines',
    'outputSchema', 'prepareArguments', 'renderCall', 'renderResult', 'renderShell', 'annotations',
    'defaultActive', 'executionMode', 'exposure', 'namespace', 'constrainedSampling', 'prepareLoadout', 'reachesTools',
    'directCallError'], 'tool');
  bounded(tool.name, 'tool name', 128);
  if (!/^[A-Za-z_][A-Za-z0-9_.:-]*$/.test(tool.name)) invalid('tool name');
  bounded(tool.description, 'tool description', 4096);
  if (!tool.description.trim() || !tool.parameters || typeof tool.parameters !== 'object' || Array.isArray(tool.parameters) || typeof tool.execute !== 'function') invalid('tool definition');
  validateSchemaProfile(tool.parameters, tool.name);
  if (tool.label !== undefined) bounded(tool.label, 'tool label', 128);
  if (tool.promptSnippet !== undefined) bounded(tool.promptSnippet, 'tool promptSnippet', 1024);
  if (tool.promptGuidelines !== undefined) {
    if (!Array.isArray(tool.promptGuidelines) || tool.promptGuidelines.length > 16) invalid('tool promptGuidelines must contain at most 16 strings');
    for (const value of tool.promptGuidelines) bounded(value, 'tool promptGuidelines entry', 1024);
  }
  for (const key of ['renderCall', 'renderResult']) if (tool[key] !== undefined && typeof tool[key] !== 'function') invalid(`tool.${key}`);
  if (tool.renderShell !== undefined && !['default', 'self'].includes(tool.renderShell)) invalid('tool.renderShell');
  if (tool.defaultActive !== undefined && typeof tool.defaultActive !== 'boolean') invalid('tool.defaultActive');
  if (tool.outputSchema !== undefined) validateSchemaProfile(tool.outputSchema, tool.name, 'outputSchema');
  if (tool.outputSchema !== undefined && (!tool.outputSchema || typeof tool.outputSchema !== 'object' || Array.isArray(tool.outputSchema))) invalid('tool.outputSchema');
  // reachesTools (Pi 1.2) is published through getAllTools; the host never
  // registers tools late, so it has nothing to wait for before a call.
  // directCallError (Pi 1.11) rewords the error for a tool the turn doesn't
  // have. The host words that error itself and never asks for another.
  for (const key of ['prepareArguments', 'prepareLoadout', 'reachesTools', 'directCallError']) if (tool[key] !== undefined && typeof tool[key] !== 'function') invalid(`tool.${key}`);
  if (tool.exposure !== undefined && !['direct', 'codemode', 'deferred', 'model-only', 'hidden'].includes(tool.exposure)) invalid('tool.exposure');
  if (tool.executionMode !== undefined && tool.executionMode !== 'sequential') unsupported('tool.executionMode', 'the host keeps extension effects exclusive');
  // These are consumed by getAllTools, never used as verified effect or replay declarations.
  if (tool.annotations !== undefined) {
    fields(tool.annotations, ['readOnlyHint', 'destructiveHint', 'idempotentHint', 'openWorldHint'], 'tool annotations');
    for (const value of Object.values(tool.annotations)) if (typeof value !== 'boolean') invalid('tool annotations must be boolean hints');
  }
  if (tool.namespace !== undefined) {
    fields(tool.namespace, ['name', 'aliases', 'description', 'instructions'], 'tool namespace');
    bounded(tool.namespace.name, 'tool namespace name', 128);
    if (tool.namespace.aliases !== undefined) {
      if (!Array.isArray(tool.namespace.aliases) || tool.namespace.aliases.length > 16) invalid('tool namespace aliases must contain at most 16 strings');
      for (const alias of tool.namespace.aliases) bounded(alias, 'tool namespace alias', 128);
    }
    for (const key of ['description', 'instructions']) if (tool.namespace[key] !== undefined) bounded(tool.namespace[key], `tool namespace ${key}`, 4096);
  }
  if (tool.constrainedSampling !== undefined && tool.constrainedSampling !== false) {
    const sampling = tool.constrainedSampling;
    if (sampling?.type === 'json_schema') {
      fields(sampling, ['type', 'strict'], 'tool constrainedSampling');
      if (!['prefer', 'require'].includes(sampling.strict)) invalid('tool constrainedSampling strict');
    } else if (sampling?.type === 'grammar') {
      fields(sampling, ['type', 'variants'], 'tool constrainedSampling');
      fields(sampling.variants, ['openai_lark', 'openai_regex'], 'tool grammar variants');
      for (const value of Object.values(sampling.variants)) bounded(value, 'tool grammar', 262144, { controls: true });
    } else invalid('tool constrainedSampling type');
  }
}

export function toolWire(name, { definition: d }) {
  return { name, description: d.description, parameters: JSON.parse(JSON.stringify(d.parameters)),
    ...(d.exposure === undefined ? {} : { exposure: d.exposure }),
    nested_execution: true,
    ...(d.prepareArguments === undefined ? {} : { prepare_arguments: true }),
    ...(d.promptSnippet === undefined ? {} : { prompt_snippet: d.promptSnippet }),
    ...(d.promptGuidelines === undefined ? {} : { prompt_guidelines: [...d.promptGuidelines] }),
    ...(d.outputSchema === undefined ? {} : { output_schema: JSON.parse(JSON.stringify(d.outputSchema)) }),
    ...(d.defaultActive === undefined ? {} : { default_active: d.defaultActive }),
    ...(!d.constrainedSampling ? {} : { constrained_sampling: plainJSON(d.constrainedSampling, 'tool constrainedSampling', 262144) }),
  };
}

export function registerTool(runtime, factory, definition) {
  validateTool(definition);
  // Inspection captures names for review, not authority. Both initialize-time
  // and late registrations need the exact grant supplied by the native host.
  if ((runtime.initializingId !== undefined || runtime.loaded) && builtinToolNames.has(definition.name)) {
    runtime.require('builtin_tool_overrides_v1');
    if (!runtime.builtinToolOverrides?.has(definition.name)) invalid(`builtin override ${definition.name} was not reviewed; configure again`);
  }
  // Pi packages/coding-agent/src/core/extensions/loader.ts:293-304 replaces
  // same-factory registrations. Native fleet ownership is a product boundary,
  // so a late Pi replacement cannot reclaim that name or its local metadata.
  if (runtime.loaded && runtime.nativeSubagentTools.has(definition.name)) {
    runtime.issues.withheldTools(factory, [definition.name]);
    return;
  }
  if (!runtime.tools.has(definition.name) && runtime.tools.size >= 256) invalid('tool registration limit');
  const entry = { definition, factory };
  if (!runtime.loaded) { runtime.tools.set(definition.name, entry); return; }
  runtime.require('dynamic_tools');
  const store = runtime.current(factory);
  // Registration changes the process-wide catalog, not one worker's session.
  runtime.assertOwner(store);
  // Pi registration is synchronous void. Reuse the transport worker so a
  // following getter sees the host ACK, not an optimistic local catalog.
  const result = runtime.transport.requestSync('tools/register', { tools: [toolWire(definition.name, entry)] }, { signal: store.controller.signal });
  fields(result, ['revision', 'tools', 'withheld'], 'tool registration acknowledgement');
  if (!Number.isSafeInteger(result.revision) || result.revision < 0 || !Array.isArray(result.tools)) invalid('host did not publish registered tool');
  const withheld = result.withheld ?? [];
  if (!Array.isArray(withheld) || result.withheld !== undefined && !withheld.length || withheld.some(name => typeof name !== 'string' || result.tools.includes(name))) invalid('tool registration withheld names');
  // Pi registers a tool even when the product tool policy disables it by
  // default (`--no-tools`): registration succeeds, the tool is never active
  // or model-visible. Only the host's explicit policy withholding counts.
  if (!result.tools.includes(definition.name) && !withheld.includes(definition.name)) invalid('host did not publish registered tool');
  runtime.tools.set(definition.name, entry);
}

export function toolSnapshot(runtime, factory) {
  runtime.require('active_tools');
  const store = runtime.current(factory);
  const result = runtime.transport.requestSync('tools/snapshot', {
    parent_request_id: store.id, resource_owner: store.state.owner,
  }, { parent: store.live ? store.id : undefined, signal: store.controller.signal });
  fields(result, ['active_tools', 'all_tools'], 'tools snapshot');
  if (!Array.isArray(result.active_tools) || !Array.isArray(result.all_tools)) invalid('tools snapshot arrays');
  return result;
}

export function getAllTools(runtime, factory, snapshot = toolSnapshot(runtime, factory)) {
  return snapshot.all_tools.map(tool => {
    const local = runtime.tools.get(tool.name);
    return { ...tool,
      ...(local?.definition.promptGuidelines === undefined ? {} : { promptGuidelines: [...local.definition.promptGuidelines] }),
      ...(local?.definition.annotations === undefined ? {} : { annotations: { ...local.definition.annotations } }),
      ...(local?.definition.namespace === undefined ? {} : { namespace: { ...local.definition.namespace } }),
      ...(local?.definition.reachesTools === undefined ? {} : { reachesTools: local.definition.reachesTools }),
      ...(local ? { sourceInfo: { path: local.factory, source: 'extension', scope: 'temporary', origin: 'top-level' } } : {}),
    };
  });
}

export function setActiveTools(runtime, factory, names) {
  if (!Array.isArray(names) || names.length > 1024) invalid('active tools'); // The host's tools/set_active bound.
  for (const name of names) bounded(name, 'active tool name', 128);
  runtime.require('active_tools');
  const store = runtime.current(factory);
  // Pi ignores unknown names. Do not optimistically claim the host applied a
  // requested set, and do not relax native product policy.
  const registered = new Set(toolSnapshot(runtime, factory).all_tools.filter(tool => tool.exposure !== 'hidden').map(tool => tool.name));
  runtime.transport.requestSync('tools/set_active', {
    parent_request_id: store.id, resource_owner: store.state.owner,
    names: [...new Set(names)].filter(name => registered.has(name)),
  }, { parent: store.live ? store.id : undefined, signal: store.controller.signal });
}

export function validateToolContent(runtime, content) {
  if (!Array.isArray(content) || content.length > 64) invalid('tool content must be an array of at most 64 parts');
  for (const part of content) {
    if (part?.type === 'text') {
      fields(part, ['type', 'text'], 'tool text');
      bounded(part.text, 'tool output', 524288, { controls: true });
    } else if (part?.type === 'image') {
      fields(part, ['type', 'data', 'mimeType'], 'tool image'); runtime.require('artifacts');
      // Base64 expands by 4/3. This admits a 5 MiB screenshot, which the host
      // accepts as decoded payload; the old 512 KiB bound rejected ordinary
      // screenshots before the host ever saw them.
      bounded(part.data, 'tool image data', 8 * 1024 * 1024, { controls: true });
      if (!/^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/.test(part.data)) invalid('tool image must be base64');
      if (!['image/png', 'image/jpeg', 'image/gif', 'image/webp'].includes(part.mimeType)) invalid('tool image mimeType');
    } else unsupported('tool content type', 'Pi supports text and image content');
  }
}

export async function toolContent(runtime, content, store) {
  validateToolContent(runtime, content);
  const parts = [];
  for (const part of content) {
    if (part?.type === 'text') {
      parts.push({ type: 'text', text: bounded(part.text, 'tool output', 524288, { controls: true }) });
    } else if (part?.type === 'image') {
      const bytes = Buffer.from(part.data, 'base64');
      const artifact = await runtime.hostCall('artifact/publish', {
        mime_type: part.mimeType, size: bytes.length, sha256: createHash('sha256').update(bytes).digest('hex'),
        data: { encoding: 'base64', data: part.data },
      }, store);
      // The host acknowledges with { artifact_id } (PROTOCOL-REFERENCE: artifact/publish).
      if (typeof artifact?.artifact_id !== 'string') invalid('artifact publication acknowledgement');
      parts.push({ type: 'image', artifact_id: artifact.artifact_id, mime_type: part.mimeType });
    } else unsupported('tool content type', 'Pi supports text and image content');
  }
  return parts;
}

// Native preparation is a separate host request before the exact schema gate.
export function prepareRegisteredArguments(runtime, params, store) {
  const entry = runtime.tools.get(params.name); if (!entry) invalid(`unknown tool ${params.name}`);
  store.factory = entry.factory;
  const value = runtime.scope.run(store, () => entry.definition.prepareArguments(params.arguments));
  return { arguments: plainJSON(value, 'prepared tool arguments', 131072) };
}

function nativePart(part) {
  if (typeof part.Text === 'string') return { type: 'text', text: part.Text };
  // Native ImageSource::Inline serializes as standard base64 (octet-ai base64_bytes).
  const image = part.Media?.Image, data = image?.source?.Inline;
  if (!image || typeof data !== 'string' || !/^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/.test(data) || typeof image.media_type !== 'string') unsupported('nested tool media', 'Pi requires verified inline image bytes and MIME type');
  return { type: 'image', data, mimeType: image.media_type };
}
export function nativeResult(value) {
  fields(value, ['content', 'is_error', 'metadata', 'structured_content', 'usage'], 'nested tool result');
  if (!Array.isArray(value.content) || typeof value.is_error !== 'boolean') invalid('nested tool result');
  if (value.usage != null) unsupported('nested tool usage', 'native aggregate usage has no lossless Pi tool-usage binding');
  return { content: value.content.map(nativePart), details: value.metadata?.pi_details,
    ...(value.structured_content === undefined ? {} : { structuredContent: value.structured_content }), isError: value.is_error };
}
export function nativeOutcome(value) {
  fields(value, ['tool_call', 'content', 'is_error', 'metadata', 'structured_content', 'usage'], 'nested tool outcome');
  fields(value.tool_call, ['id', 'name', 'arguments'], 'nested tool call');
  bounded(value.tool_call.id, 'nested tool call id', 256);
  bounded(value.tool_call.name, 'nested tool call name', 128);
  const { tool_call, ...result } = value;
  return { toolCall: tool_call, result: nativeResult(result), isError: value.is_error };
}

// Reuse the existing native composition sidecar contract, validating identity,
// exact bytes and digest before any JSON is consumed. No arbitrary host path.
export async function compositionReply(runtime, reply, key) {
  const reference = reply[`${key}_file`];
  if (reference === undefined) return key === 'value' ? reply.value : reply;
  fields(reference, ['path', 'bytes', 'sha256'], 'composition sidecar');
  const directory = process.env.OCTET_EXTENSION_SCRATCH;
  if (!directory || !isAbsolute(directory) || !/^[A-Za-z0-9_.-]{1,256}$/.test(reference.path) || ['.', '..'].includes(reference.path)
    || !Number.isSafeInteger(reference.bytes) || reference.bytes < 1 || reference.bytes > 8 * 1024 * 1024 || !/^[a-f0-9]{64}$/.test(reference.sha256)) invalid('composition sidecar reference');
  const path = join(directory, reference.path); let handle;
  try {
    const before = await lstat(path); if (!before.isFile() || before.isSymbolicLink()) invalid('composition sidecar type');
    handle = await open(path, constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0) | (constants.O_NONBLOCK ?? 0));
    const stat = await handle.stat();
    if (!stat.isFile() || stat.size !== reference.bytes || stat.dev !== before.dev || stat.ino !== before.ino) invalid('composition sidecar identity');
    const bytes = Buffer.alloc(reference.bytes + 1); let length = 0;
    while (length < bytes.length) { const read = await handle.read(bytes, length, bytes.length - length, length); if (!read.bytesRead) break; length += read.bytesRead; }
    if (length !== reference.bytes || (await handle.stat()).size !== reference.bytes || createHash('sha256').update(bytes.subarray(0, length)).digest('hex') !== reference.sha256) invalid('composition sidecar bytes');
    return JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(bytes.subarray(0, length)));
  } finally { try { await handle?.close(); } finally { await unlink(path).catch(error => { if (error.code !== 'ENOENT') throw error; }); } }
}

export async function createToolContext(runtime, params, store, context) {
  store.factory = runtime.tools.get(params.name)?.factory;
  if (!runtime.features.has('tool_composition_v1')) return context;
  const executeTool = async (name, args, options = {}) => {
    bounded(name, 'nested tool name', 128);
    if (['hidden', 'model-only'].includes(runtime.tools.get(name)?.definition.exposure)) invalid(`tool ${name} is not callable from other tools`);
    fields(options, ['signal', 'onUpdate'], 'executeTool options');
    if (options.onUpdate !== undefined && typeof options.onUpdate !== 'function') invalid('executeTool onUpdate');
    const controller = new AbortController(), signals = [store.controller.signal, options.signal].filter(Boolean);
    const abort = event => controller.abort(event.target.reason);
    for (const signal of signals) { if (!(signal instanceof AbortSignal)) invalid('executeTool signal'); if (signal.aborted) controller.abort(signal.reason); else signal.addEventListener('abort', abort, { once: true }); }
    try {
      const reply = await runtime.transport.request('composition/call', { parent_request_id: store.id, name, arguments: plainJSON(args, 'nested arguments', 131072), full_outcome: true,
        ...(options.onUpdate === undefined ? {} : { updates: true }) }, { parent: store.id, signal: controller.signal,
        ...(options.onUpdate === undefined ? {} : { onUpdate: value => runtime.scope.run(store, () => options.onUpdate(nativeResult(value))) }) });
      return nativeOutcome(await compositionReply(runtime, reply, 'value'));
    } finally { for (const signal of signals) signal.removeEventListener('abort', abort); }
  };
  const tools = () => {
    const reply = runtime.transport.requestSync('composition/context', { parent_request_id: store.id }, { parent: store.id, signal: store.controller.signal });
    let catalog = reply;
    if (reply.context_file !== undefined) {
      const reference = reply.context_file, directory = process.env.OCTET_EXTENSION_SCRATCH;
      fields(reference, ['path', 'bytes', 'sha256'], 'composition sidecar');
      if (!directory || !isAbsolute(directory) || !/^[A-Za-z0-9_.-]{1,256}$/.test(reference.path) || ['.', '..'].includes(reference.path)
        || !Number.isSafeInteger(reference.bytes) || reference.bytes < 1 || reference.bytes > 8 * 1024 * 1024 || !/^[a-f0-9]{64}$/.test(reference.sha256)) invalid('composition sidecar reference');
      const path = join(directory, reference.path), before = lstatSync(path); let fd;
      if (!before.isFile() || before.isSymbolicLink()) invalid('composition sidecar type');
      try {
        fd = openSync(path, constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0) | (constants.O_NONBLOCK ?? 0));
        const stat = fstatSync(fd);
        if (!stat.isFile() || stat.size !== reference.bytes || stat.dev !== before.dev || stat.ino !== before.ino) invalid('composition sidecar identity');
        const bytes = Buffer.alloc(reference.bytes + 1); let length = 0;
        while (length < bytes.length) { const read = readSync(fd, bytes, length, bytes.length - length, length); if (!read) break; length += read; }
        if (length !== reference.bytes || fstatSync(fd).size !== reference.bytes || createHash('sha256').update(bytes.subarray(0, length)).digest('hex') !== reference.sha256) invalid('composition sidecar bytes');
        catalog = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(bytes.subarray(0, length)));
      } finally { if (fd !== undefined) closeSync(fd); unlinkSync(path); }
    }
    if (!Array.isArray(catalog.tools)) invalid('nested tool catalog');
    return catalog.tools.filter(tool => !['hidden', 'model-only'].includes(tool.exposure ?? runtime.tools.get(tool.name)?.definition.exposure)).map(tool => ({ name: tool.name, label: runtime.tools.get(tool.name)?.definition.label ?? tool.name,
      description: tool.description, parameters: tool.parameters, ...(tool.output_schema === undefined ? {} : { outputSchema: tool.output_schema }),
      execute: async (_id, args, signal, onUpdate) => (await executeTool(tool.name, args, { signal, ...(onUpdate === undefined ? {} : { onUpdate }) })).result }));
  };
  Object.defineProperties(context, { tools: { get: tools, enumerable: true }, executeTool: { value: executeTool, enumerable: true } });
  return context;
}

export function prepareToolLoadout(runtime, store, declared) {
  if (!Array.isArray(declared)) invalid('declared tool loadout');
  const callbacks = declared.flatMap(tool => {
    const entry = runtime.tools.get(tool.name); return entry?.definition.prepareLoadout ? [entry] : [];
  });
  if (!callbacks.length) return undefined;
  const snapshot = toolSnapshot(runtime, store.factory), all = getAllTools(runtime, store.factory, snapshot), active = new Set(snapshot.active_tools);
  const signature = JSON.stringify([declared, all, snapshot.active_tools]);
  const previous = store.state.piToolLoadout;
  if (previous?.signature === signature && previous.callbacks.every((entry, index) => entry === callbacks[index]) && previous.callbacks.length === callbacks.length) return previous.projection;
  const descriptor = tool => ({ ...tool, label: runtime.tools.get(tool.name)?.definition.label ?? tool.name });
  const loadout = { declared: declared.map(descriptor), callable: all.filter(tool => tool.exposure === 'codemode' || tool.exposure === 'deferred' || (active.has(tool.name) && (tool.exposure ?? 'direct') === 'direct')).map(descriptor),
    registered: all.map(descriptor), getExposure: name => all.find(tool => tool.name === name)?.exposure ?? 'direct',
    getNamespace: name => runtime.tools.get(name)?.definition.namespace,
    getPromptGuidelines: name => all.find(tool => tool.name === name)?.promptGuidelines ?? [] };
  const descriptions = new Map(), hidden = new Set();
  for (const entry of callbacks) {
    try {
      const changes = runtime.scope.run({ ...store, factory: entry.factory }, () => entry.definition.prepareLoadout(loadout));
      if (changes === undefined) continue;
      fields(changes, ['descriptions', 'hiddenDeclarations'], 'prepareLoadout result');
      if (changes.descriptions !== undefined) {
        const clean = plainJSON(changes.descriptions, 'loadout descriptions', 1048576);
        if (!clean || Array.isArray(clean) || typeof clean !== 'object') invalid('loadout descriptions');
        for (const [name, description] of Object.entries(clean)) descriptions.set(name, bounded(description, 'loadout description', 65536, { controls: true }));
      }
      if (changes.hiddenDeclarations !== undefined) {
        if (!Array.isArray(changes.hiddenDeclarations) || changes.hiddenDeclarations.length > 256) invalid('hidden declarations');
        for (const name of changes.hiddenDeclarations) hidden.add(bounded(name, 'hidden declaration', 128));
      }
    } catch (error) { runtime.backgroundError(error); }
  }
  const projection = declared.filter(tool => !hidden.has(tool.name)).map(tool => descriptions.has(tool.name) ? { ...tool, description: descriptions.get(tool.name) } : tool);
  store.state.piToolLoadout = { signature, callbacks, projection };
  return projection;
}

export async function executeRegisteredTool(runtime, params, store, context, definition = runtime.tools.get(params.name)?.definition) {
  const tool = runtime.tools.get(params.name); if (!tool) invalid(`unknown tool ${params.name}`);
  store.factory = tool.factory; let sequence = 0, settled = false, queued = 0, tail = Promise.resolve();
  const update = runtime.features.has('request_progress') ? result => {
    if (settled) return; // Pi ignores callbacks made after execute settles.
    // A partial result has the type of a final one. Pi counts usage only from the latter.
    fields(result, ['content', 'details', 'structuredContent', 'isError', 'usage'], 'tool update');
    store.controller.signal.throwIfAborted();
    if (queued >= 64) invalid('tool update queue exceeds 64 pending results');
    // Snapshot immediately, then serialize artifact publication and delivery so
    // a slower image update cannot overtake a later text/details update.
    const snapshot = plainJSON({ ...Object.fromEntries(Object.entries(result).filter(([, value]) => value !== undefined)),
      ...(result.details === undefined ? {} : { details: plainJSON(result.details, 'tool update details', 65536, { omitUndefined: true }) }),
    }, 'tool update', 1048576);
    if (snapshot.isError !== undefined && typeof snapshot.isError !== 'boolean') invalid('tool update isError must be boolean');
    queued++;
    const pending = tail.then(async () => {
      store.controller.signal.throwIfAborted();
      const content = await toolContent(runtime, snapshot.content, store);
      return runtime.transport.notify('$/progress', { request_id: store.id, sequence: ++sequence,
        event: { type: 'partial_result', result: { content, is_error: snapshot.isError ?? false,
          ...(snapshot.details === undefined ? {} : { metadata: { pi_details: plainJSON(snapshot.details, 'tool update details') } }),
          ...(snapshot.structuredContent === undefined ? {} : { structured_content: plainJSON(snapshot.structuredContent, 'tool update structured content', 262144) }) } } });
    });
    tail = pending;
    pending.then(() => { queued--; }, () => { queued--; });
    runtime.track(pending, store);
  } : undefined;
  let result;
  try { result = await runtime.scope.run(store, () => definition.execute(String(store.id), params.arguments, store.controller.signal, update, context)); }
  finally { settled = true; }
  fields(result, ['content', 'details', 'isError', 'structuredContent', 'usage'], 'tool result');
  let usage, piUsage;
  if (result.usage !== undefined) {
    try {
      piUsage = plainJSON(result.usage, 'tool result usage', 4096, { omitUndefined: true });
      usage = reportedToolUsage(runtime, store, piUsage);
    } catch (error) {
      // The work is done and paid for. Unreadable usage loses the count, never the result.
      if (error?.code !== -32602) throw error;
      runtime.issues.unreadableUsage(tool.factory);
    }
  }
  if (result.isError !== undefined && typeof result.isError !== 'boolean') invalid('tool isError must be boolean');
  const content = await toolContent(runtime, result.content, store);
  await runtime.flush(store);
  return { content, is_error: result.isError ?? false,
    ...(result.details === undefined && !usage ? {} : { metadata: {
      ...(result.details === undefined ? {} : { pi_details: plainJSON(result.details, 'tool details', 65536, { omitUndefined: true }) }),
      ...(usage ? { pi_usage: piUsage } : {}) } }),
    ...(result.structuredContent === undefined ? {} : { structured_content: plainJSON(result.structuredContent, 'structured content', 262144) }),
    ...(usage ? { usage } : {}),
  };
}
