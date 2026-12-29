// Pure data functions for context-view. No file system access here.

const PART_TYPES = ['system', 'tools', 'you', 'harness', 'summary', 'thinking', 'answer', 'call', 'result'];

function hashText(value) {
  let h1 = 0x811c9dc5;
  let h2 = 0x9e3779b9;
  for (let i = 0; i < value.length; i++) {
    const c = value.charCodeAt(i);
    h1 ^= c;
    h1 = Math.imul(h1, 0x01000193) >>> 0;
    h2 = Math.imul(h2 ^ c, 0x85ebca6b) >>> 0;
  }
  return h1.toString(16).padStart(8, '0') + h2.toString(16).padStart(8, '0');
}

function createPartStore() {
  const byId = new Map();
  return {
    add(type, label, text) {
      const id = hashText(type + '\u0000' + text);
      let part = byId.get(id);
      if (!part) {
        part = { id, type, label: label || type, text, tokens: text.length / 4 };
        byId.set(id, part);
      } else if (label && (part.label === 'tool' || part.label === 'Tool')) {
        part.label = label;
      }
      return part;
    },
    toObject() {
      const out = {};
      for (const [id, part] of byId) out[id] = part;
      return out;
    },
    get(id) {
      return byId.get(id);
    },
  };
}

function splitSummary(text) {
  const openMatch = /<harness\b[^>]*\bkind\s*=\s*["']lcm_memory["'][^>]*>/.exec(text);
  const start = openMatch ? openMatch.index + openMatch[0].length : 0;
  const closeIdx = text.lastIndexOf('</harness>');
  const end = closeIdx >= start ? closeIdx : text.length;
  const prefix = text.slice(0, start);
  const body = text.slice(start, end);
  const suffix = text.slice(end);
  if (!body.trim()) return [{ type: 'summary', label: 'Summary', text }];

  const newMarker = /^## (?:The user's standing rules|What the user said that still applies|Earlier turns|The running request, word for word|Turns?\s+\d+[^\n]*)\r?$/gm;
  const oldMarker = /^## Summary\b[^\n]*\r?$/gm;
  let markers = [...body.matchAll(newMarker)];
  let oldForm = false;
  if (!markers.length) {
    markers = [...body.matchAll(oldMarker)];
    oldForm = true;
  }
  if (!markers.length) return [{ type: 'summary', label: 'Summary', text }];

  const pieces = [];
  for (let i = 0; i < markers.length; i++) {
    const segStart = i === 0 ? 0 : markers[i].index;
    const segEnd = i + 1 < markers.length ? markers[i + 1].index : body.length;
    const seg = body.slice(segStart, segEnd);
    const heading = markers[i][0].replace(/\r$/, '');
    if (oldForm) {
      const num = /^##\s+Summary\s+(\d+)/.exec(heading);
      pieces.push({ type: 'summary', label: num ? `Summary ${num[1]}` : 'Summary', text: seg });
      continue;
    }
    if (/^## Earlier turns\b/.test(heading)) {
      const nl = seg.indexOf('\n');
      const headingText = nl < 0 ? seg : seg.slice(0, nl + 1);
      const rest = nl < 0 ? '' : seg.slice(nl + 1);
      const lines = rest.match(/[^\n]*\n|[^\n]+$/g) || [];
      let pre = headingText;
      const lineParts = [];
      for (const line of lines) {
        if (/^- /.test(line)) {
          const turn = /^- ([^\n]*)/.exec(line);
          let label = 'Earlier turn';
          if (turn) {
            label = turn[1].trim().slice(0, 80);
          }
          lineParts.push({ type: 'summary', label, text: pre + line });
          pre = '';
        } else if (lineParts.length) {
          lineParts[lineParts.length - 1].text += line;
        } else {
          pre += line;
        }
      }
      if (lineParts.length) {
        for (const p of lineParts) pieces.push(p);
      } else {
        pieces.push({ type: 'summary', label: 'Earlier turns', text: pre });
      }
      continue;
    }
    const cleanHeading = heading.replace(/^##\s+/, '').trim();
    let label = 'Summary section';
    if (/^(?:The user's standing rules|What the user said)/.test(cleanHeading)) label = 'What the user said that still applies';
    else if (/^The running request, word for word/.test(cleanHeading)) label = 'Running request';
    else if (/^Turns?\s+\d+/.test(cleanHeading)) label = cleanHeading.slice(0, 80);

    const lookup = /\n\n((?:History lookup:|Continue from this memory\.)[\s\S]*)$/.exec(seg);
    if (lookup) {
      const base = seg.slice(0, lookup.index);
      const tail = seg.slice(lookup.index);
      if (base) pieces.push({ type: 'summary', label, text: base });
      pieces.push({ type: 'summary', label: 'History lookup', text: tail });
    } else {
      pieces.push({ type: 'summary', label, text: seg });
    }
  }
  if (!pieces.length) return [{ type: 'summary', label: 'Summary', text }];
  pieces[0].text = prefix + pieces[0].text;
  pieces[pieces.length - 1].text = pieces[pieces.length - 1].text + suffix;
  return pieces;
}

// Splits one user-role text into typed pieces and harness/summary blocks, covering every character.
function splitUserText(text, emit) {
  if (!text) return;
  const re = /<harness\b[^>]*>[\s\S]*?<\/harness>/g;
  const nodes = [];
  let last = 0;
  let match;
  while ((match = re.exec(text))) {
    if (match.index > last) {
      const gap = text.slice(last, match.index);
      if (gap.trim() === '') nodes.push({ ws: gap });
      else nodes.push({ type: 'you', label: 'You', text: gap });
    }
    const raw = match[0];
    const kindMatch = /^<harness\b[^>]*\bkind\s*=\s*["']([^"']*)["']/.exec(raw);
    const kind = kindMatch ? kindMatch[1] : '';
    if (kind === 'lcm_memory') {
      nodes.push({ summaryRaw: raw });
    } else {
      const label = harnessLabel(kind);
      nodes.push({ type: 'harness', label, text: raw });
    }
    last = re.lastIndex;
  }
  if (last < text.length) {
    const tail = text.slice(last);
    if (tail.trim() === '') nodes.push({ ws: tail });
    else nodes.push({ type: 'you', label: 'You', text: tail });
  }
  if (!nodes.length) {
    emit('you', 'You', text);
    return;
  }
  const out = [];
  let pending = '';
  for (const node of nodes) {
    if (node.ws !== undefined) {
      pending += node.ws;
      continue;
    }
    if (node.summaryRaw !== undefined) {
      const pieces = splitSummary(node.summaryRaw);
      if (pieces.length) {
        pieces[0].text = pending + pieces[0].text;
        pending = '';
        for (const p of pieces) out.push(p);
      }
    } else {
      out.push({ type: node.type, label: node.label, text: pending + node.text });
      pending = '';
    }
  }
  if (pending) {
    if (out.length) out[out.length - 1].text += pending;
    else out.push({ type: 'you', label: 'You', text: pending });
  }
  for (const p of out) if (p.text.length) emit(p.type, p.label, p.text);
}

function textFromToolContent(content) {
  if (typeof content === 'string') return content;
  if (content == null) return '';
  if (Array.isArray(content)) {
    return content
      .map((b) => {
        if (typeof b === 'string') return b;
        if (!b || typeof b !== 'object') return '';
        if (b.type === 'text' && typeof b.text === 'string') return b.text;
        if (b.type === 'image' || b.type === 'image_url') return '[image]';
        return typeof b.text === 'string' ? b.text : '';
      })
      .join('\n');
  }
  return String(content);
}

function parseArgs(raw) {
  if (typeof raw === 'string') {
    const trimmed = raw.trim();
    if (!trimmed) return {};
    try {
      return JSON.parse(trimmed);
    } catch {
      return raw;
    }
  }
  return raw == null ? {} : raw;
}

function formatArgValue(value) {
  if (value == null) return '';
  if (typeof value === 'string') return value;
  if (typeof value === 'number' || typeof value === 'boolean') return String(value);
  if (Array.isArray(value)) {
    return value.map((v) => formatArgValue(v)).join(' ');
  }
  try {
    return JSON.stringify(value);
  } catch {
    return String(value);
  }
}

function mostTellingArgument(args) {
  const value = typeof args === 'string' ? parseArgs(args) : args;
  if (value && typeof value === 'object' && !Array.isArray(value)) {
    const preferred = ['command', 'cmd', 'file_path', 'path', 'paths', 'pattern', 'query', 'url', 'prompt', 'text', 'code', 'description', 'name', 'id', 'input', 'args', 'argv'];
    for (const key of preferred) {
      if (Object.prototype.hasOwnProperty.call(value, key)) {
        const s = formatArgValue(value[key]).replace(/\s+/g, ' ').trim();
        if (s) return s;
      }
    }
    for (const v of Object.values(value)) {
      const s = formatArgValue(v).replace(/\s+/g, ' ').trim();
      if (s) return s;
    }
    return '';
  }
  return formatArgValue(value).replace(/\s+/g, ' ').trim();
}

function callLabel(name, args) {
  const arg = mostTellingArgument(args);
  const label = arg ? `${name} ${arg}` : String(name);
  return label.length > 80 ? label.slice(0, 77) + '...' : label;
}

function callText(name, args) {
  let pretty;
  if (typeof args === 'string') {
    const trimmed = args.trim();
    try {
      pretty = JSON.stringify(JSON.parse(trimmed), null, 2);
    } catch {
      pretty = trimmed;
    }
  } else {
    try {
      pretty = JSON.stringify(args ?? {}, null, 2);
    } catch {
      pretty = String(args);
    }
  }
  return `${name}\n${pretty}`;
}

function parseRequest(body) {
  const parts = [];
  let model = '';
  if (!body || typeof body !== 'object') return { parts, model };
  if (typeof body.model === 'string') model = body.model;
  const emit = (type, label, text) => {
    if (typeof text === 'string' && text.length) parts.push({ type, label, text });
  };
  const messages = Array.isArray(body.messages) ? body.messages : [];
  const anthropic =
    body.system !== undefined ||
    (Array.isArray(body.tools) && body.tools.some((t) => t && typeof t === 'object' && t.input_schema)) ||
    messages.some(
      (m) =>
        m &&
        Array.isArray(m.content) &&
        m.content.some((b) => b && ['tool_result', 'tool_use', 'thinking', 'redacted_thinking'].includes(b.type)),
    );

  const pushTools = () => {
    if (Array.isArray(body.tools) && body.tools.length) {
      emit('tools', `${body.tools.length} tool${body.tools.length === 1 ? '' : 's'}`, JSON.stringify(body.tools, null, 2));
    }
  };
  const callNames = new Map();

  if (anthropic) {
    let systemText = '';
    if (typeof body.system === 'string') systemText = body.system;
    else if (Array.isArray(body.system)) {
      systemText = body.system
        .map((b) => (typeof b === 'string' ? b : b && typeof b.text === 'string' ? b.text : ''))
        .join('\n');
    }
    if (systemText) emit('system', 'System prompt', systemText);
    pushTools();

    for (const msg of messages) {
      if (!msg || typeof msg !== 'object') continue;
      const role = msg.role;
      if (role === 'assistant') {
        if (typeof msg.content === 'string') {
          if (msg.content) emit('answer', 'Answer', msg.content);
          continue;
        }
        if (!Array.isArray(msg.content)) continue;
        for (const block of msg.content) {
          if (!block || typeof block !== 'object') continue;
          if (block.type === 'thinking') {
            if (typeof block.thinking === 'string' && block.thinking) emit('thinking', 'Thinking', block.thinking);
          } else if (block.type === 'text') {
            if (typeof block.text === 'string' && block.text) emit('answer', 'Answer', block.text);
          } else if (block.type === 'tool_use') {
            const name = typeof block.name === 'string' && block.name ? block.name : 'tool';
            const args = block.input == null ? {} : block.input;
            if (block.id) callNames.set(block.id, name);
            emit('call', callLabel(name, args), callText(name, args));
          } else if (block.type === 'image') {
            emit('answer', 'Answer', '[image]');
          }
        }
      } else if (role === 'user') {
        if (typeof msg.content === 'string') {
          splitUserText(msg.content, emit);
          continue;
        }
        if (!Array.isArray(msg.content)) continue;
        for (const block of msg.content) {
          if (!block || typeof block !== 'object') continue;
          if (block.type === 'text') {
            splitUserText(typeof block.text === 'string' ? block.text : '', emit);
          } else if (block.type === 'tool_result') {
            const name = callNames.get(block.tool_use_id) || 'tool';
            const text = textFromToolContent(block.content);
            if (text.length) emit('result', name, text);
          } else if (block.type === 'image') {
            emit('you', 'You', '[image]');
          } else if (typeof block.text === 'string') {
            splitUserText(block.text, emit);
          }
        }
      } else if (role === 'system') {
        const text = textFromToolContent(msg.content);
        if (text) emit('system', 'System prompt', text);
      }
    }
    return { parts, model };
  }

  // OpenAI chat completions body.
  let toolsPushed = false;
  const pushToolsOnce = () => {
    if (toolsPushed) return;
    toolsPushed = true;
    pushTools();
  };
  for (let i = 0; i < messages.length; i++) {
    const msg = messages[i] || {};
    if (msg.role === 'system' || msg.role === 'developer') {
      const text = textFromToolContent(msg.content);
      if (text) emit('system', 'System prompt', text);
      continue;
    }
    pushToolsOnce();
    if (msg.role === 'user') {
      if (typeof msg.content === 'string') {
        splitUserText(msg.content, emit);
      } else if (Array.isArray(msg.content)) {
        for (const block of msg.content) {
          if (!block || typeof block !== 'object') continue;
          if (block.type === 'text') splitUserText(typeof block.text === 'string' ? block.text : '', emit);
          else if (block.type === 'image_url' || block.type === 'image') emit('you', 'You', '[image]');
          else if (typeof block.text === 'string') splitUserText(block.text, emit);
        }
      } else if (msg.content != null) {
        splitUserText(String(msg.content), emit);
      }
    } else if (msg.role === 'assistant') {
      const reasoning =
        typeof msg.reasoning_content === 'string' && msg.reasoning_content
          ? msg.reasoning_content
          : typeof msg.reasoning === 'string'
            ? msg.reasoning
            : '';
      if (reasoning) emit('thinking', 'Thinking', reasoning);
      if (typeof msg.content === 'string') {
        if (msg.content) emit('answer', 'Answer', msg.content);
      } else if (Array.isArray(msg.content)) {
        for (const block of msg.content) {
          if (!block || typeof block !== 'object') continue;
          if (block.type === 'text' || block.type === 'output_text') {
            if (typeof block.text === 'string' && block.text) emit('answer', 'Answer', block.text);
          } else if (block.type === 'thinking' || block.type === 'reasoning') {
            const t = block.thinking || block.text || '';
            if (t) emit('thinking', 'Thinking', t);
          } else if (block.type === 'tool_use') {
            const name = typeof block.name === 'string' && block.name ? block.name : 'tool';
            const args = block.input == null ? {} : block.input;
            emit('call', callLabel(name, args), callText(name, args));
          }
        }
      }
      const calls = Array.isArray(msg.tool_calls) ? msg.tool_calls : msg.function_call ? [{ function: msg.function_call }] : [];
      for (const call of calls) {
        if (!call || typeof call !== 'object') continue;
        const fn = call.function || call;
        const name = typeof fn.name === 'string' && fn.name ? fn.name : typeof call.name === 'string' && call.name ? call.name : 'tool';
        if (call.id) callNames.set(call.id, name);
        const args = parseArgs(fn.arguments ?? call.arguments ?? {});
        emit('call', callLabel(name, args), callText(name, args));
      }
    } else if (msg.role === 'tool' || msg.role === 'function') {
      const name = callNames.get(msg.tool_call_id) || msg.name || 'tool';
      const text = textFromToolContent(msg.content);
      if (text.length) emit('result', name, text);
    } else if (typeof msg.content === 'string') {
      splitUserText(msg.content, emit);
    }
  }
  pushToolsOnce();
  return { parts, model };
}

function num(value) {
  const n = Number(value);
  return Number.isFinite(n) ? n : 0;
}

function extractUsage(usage) {
  if (!usage || typeof usage !== 'object') return null;
  const hasOpenAi = 'prompt_tokens' in usage || 'completion_tokens' in usage;
  const hasGeneric = 'input_tokens' in usage || 'output_tokens' in usage;
  const hasCache = 'cache_read_input_tokens' in usage || 'cache_creation_input_tokens' in usage;
  if (!hasOpenAi && !hasGeneric && !hasCache) return null;
  if (hasOpenAi) {
    const input = num(usage.prompt_tokens ?? usage.input_tokens);
    const details = usage.prompt_tokens_details || usage.input_tokens_details || {};
    const cached = num(
      details.cached_tokens ??
        usage.cache_read_input_tokens ??
        usage.cache_read_tokens ??
        usage.prompt_cache_hit_tokens ??
        usage.cached_tokens,
    );
    const output = num(usage.completion_tokens ?? usage.output_tokens);
    return { input, cached, output };
  }
  const cacheRead = num(usage.cache_read_input_tokens ?? usage.cache_read_tokens ?? usage.cached_tokens);
  const cacheCreate = num(usage.cache_creation_input_tokens ?? usage.cache_creation_tokens);
  const details = usage.input_tokens_details || {};
  const anthropicStyle = hasCache;
  const cached = cacheRead || num(details.cached_tokens) || num(usage.prompt_cache_hit_tokens);
  const input = num(usage.input_tokens) + (anthropicStyle ? cacheRead + cacheCreate : 0);
  const output = num(usage.output_tokens ?? usage.completion_tokens);
  return { input, cached, output };
}

function mergeUsage(target, source) {
  if (!source || typeof source !== 'object') return;
  for (const [key, value] of Object.entries(source)) {
    if (value && typeof value === 'object' && !Array.isArray(value)) {
      target[key] = { ...(target[key] && typeof target[key] === 'object' ? target[key] : {}), ...value };
    } else if (value !== undefined && value !== null) {
      target[key] = value;
    }
  }
}

function parseResponse(raw) {
  const result = { parts: [], usage: null, hasUsage: false };
  if (typeof raw !== 'string' || !raw.trim()) return result;
  const usageAccum = {};
  const addUsage = (u) => {
    if (u && typeof u === 'object' && Object.keys(u).length) mergeUsage(usageAccum, u);
  };
  const isSse = /(^|\n)(data:|event:)/.test(raw);

  const makeCallPart = (name, args) => {
    const safeName = name || 'tool';
    return { type: 'call', label: callLabel(safeName, args), text: callText(safeName, args) };
  };
  const pushAnthropicBlocks = (blocks) => {
    for (const block of blocks) {
      if (!block || typeof block !== 'object') continue;
      if (block.type === 'thinking') {
        if (typeof block.thinking === 'string' && block.thinking) {
          result.parts.push({ type: 'thinking', label: 'Thinking', text: block.thinking });
        }
      } else if (block.type === 'text') {
        if (typeof block.text === 'string' && block.text) {
          result.parts.push({ type: 'answer', label: 'Answer', text: block.text });
        }
      } else if (block.type === 'tool_use') {
        result.parts.push(makeCallPart(block.name || 'tool', block.input == null ? {} : block.input));
      }
    }
  };
  const pushOpenAiMessage = (message) => {
    if (!message || typeof message !== 'object') return;
    const reasoning =
      typeof message.reasoning_content === 'string' && message.reasoning_content
        ? message.reasoning_content
        : typeof message.reasoning === 'string'
          ? message.reasoning
          : '';
    if (reasoning) result.parts.push({ type: 'thinking', label: 'Thinking', text: reasoning });
    if (typeof message.content === 'string') {
      if (message.content) result.parts.push({ type: 'answer', label: 'Answer', text: message.content });
    } else if (Array.isArray(message.content)) {
      for (const block of message.content) {
        if (block && block.type === 'text' && typeof block.text === 'string' && block.text) {
          result.parts.push({ type: 'answer', label: 'Answer', text: block.text });
        }
      }
    }
    const calls = Array.isArray(message.tool_calls) ? message.tool_calls : [];
    for (const call of calls) {
      if (!call || typeof call !== 'object') continue;
      const fn = call.function || call;
      const name = typeof fn.name === 'string' && fn.name ? fn.name : 'tool';
      result.parts.push(makeCallPart(name, parseArgs(fn.arguments ?? call.arguments ?? {})));
    }
  };

  if (!isSse) {
    let obj;
    try {
      obj = JSON.parse(raw);
    } catch {
      return result;
    }
    if (obj && typeof obj === 'object') {
      if (obj.type === 'message' && Array.isArray(obj.content)) {
        addUsage(obj.usage);
        pushAnthropicBlocks(obj.content);
      } else if (Array.isArray(obj.choices) && obj.choices.length) {
        const choice = obj.choices[0] || {};
        addUsage(obj.usage);
        pushOpenAiMessage(choice.message || choice.delta || {});
      } else if (obj.content && Array.isArray(obj.content)) {
        addUsage(obj.usage);
        pushAnthropicBlocks(obj.content);
      } else if (obj.usage) {
        addUsage(obj.usage);
      }
    }
    const extracted = extractUsage(usageAccum);
    if (extracted) {
      result.usage = extracted;
      result.hasUsage = true;
    }
    return result;
  }

  // SSE stream (OpenAI chunks or Anthropic events), tolerant of a cut-off tail.
  let text = '';
  let reasoningContent = '';
  let openRouterReasoning = '';
  const streamCalls = new Map();
  const anthropicBlocks = new Map();
  const handleOpenAiChunk = (obj) => {
    addUsage(obj.usage);
    const choice = Array.isArray(obj.choices) ? obj.choices[0] : null;
    if (!choice || typeof choice !== 'object') return;
    const d = choice.delta || choice.message || {};
    if (!d || typeof d !== 'object') return;
    if (typeof d.content === 'string') text += d.content;
    else if (Array.isArray(d.content)) {
      for (const b of d.content) if (b && b.type === 'text' && typeof b.text === 'string') text += b.text;
    }
    if (typeof d.reasoning_content === 'string') reasoningContent += d.reasoning_content;
    if (typeof d.reasoning === 'string') openRouterReasoning += d.reasoning;
    if (Array.isArray(d.tool_calls)) {
      for (let i = 0; i < d.tool_calls.length; i++) {
        const frag = d.tool_calls[i];
        if (!frag || typeof frag !== 'object') continue;
        const idx = frag.index ?? i;
        let entry = streamCalls.get(idx);
        if (!entry) {
          entry = { id: '', name: '', args: '' };
          streamCalls.set(idx, entry);
        }
        if (typeof frag.id === 'string' && frag.id) entry.id += frag.id;
        const fn = frag.function || frag;
        if (typeof fn.name === 'string' && fn.name) entry.name += fn.name;
        if (typeof fn.arguments === 'string') entry.args += fn.arguments;
        else if (fn.arguments != null) entry.args += JSON.stringify(fn.arguments);
      }
    }
  };
  const handleAnthropicEvent = (obj) => {
    switch (obj.type) {
      case 'message_start': {
        const msg = obj.message || {};
        addUsage(msg.usage);
        if (Array.isArray(msg.content) && msg.content.length) {
          msg.content.forEach((b, i) => {
            if (b && typeof b === 'object') {
              anthropicBlocks.set(i, {
                type: b.type,
                text: typeof b.text === 'string' ? b.text : '',
                thinking: typeof b.thinking === 'string' ? b.thinking : '',
                name: typeof b.name === 'string' ? b.name : '',
                id: typeof b.id === 'string' ? b.id : '',
                argsString: b.type === 'tool_use' && b.input && Object.keys(b.input).length ? JSON.stringify(b.input) : '',
              });
            }
          });
        }
        break;
      }
      case 'content_block_start': {
        const idx = obj.index ?? 0;
        const b = obj.content_block || {};
        const entry = {
          type: b.type,
          text: typeof b.text === 'string' ? b.text : '',
          thinking: typeof b.thinking === 'string' ? b.thinking : '',
          name: typeof b.name === 'string' ? b.name : '',
          id: typeof b.id === 'string' ? b.id : '',
          argsString: b.type === 'tool_use' && b.input && Object.keys(b.input).length ? JSON.stringify(b.input) : '',
        };
        anthropicBlocks.set(idx, entry);
        break;
      }
      case 'content_block_delta': {
        const idx = obj.index ?? 0;
        const delta = obj.delta || {};
        let entry = anthropicBlocks.get(idx);
        if (!entry) {
          entry = { type: delta.type, text: '', thinking: '', name: '', id: '', argsString: '' };
          anthropicBlocks.set(idx, entry);
        }
        if (delta.type === 'text_delta') {
          entry.type = 'text';
          entry.text = (entry.text || '') + (typeof delta.text === 'string' ? delta.text : '');
        } else if (delta.type === 'thinking_delta') {
          entry.type = 'thinking';
          entry.thinking = (entry.thinking || '') + (typeof delta.thinking === 'string' ? delta.thinking : '');
        } else if (delta.type === 'input_json_delta') {
          entry.type = 'tool_use';
          entry.argsString = (entry.argsString || '') + (typeof delta.partial_json === 'string' ? delta.partial_json : '');
        }
        break;
      }
      case 'message_delta':
        addUsage(obj.usage);
        break;
      default:
        break;
    }
  };
  const handleEvent = (obj) => {
    if (!obj || typeof obj !== 'object') return;
    if (typeof obj.type === 'string' && ['message_start', 'content_block_start', 'content_block_delta', 'content_block_stop', 'message_delta', 'message_stop', 'ping', 'error'].includes(obj.type)) {
      handleAnthropicEvent(obj);
    } else if (obj.type === 'message' && Array.isArray(obj.content)) {
      addUsage(obj.usage);
      pushAnthropicBlocks(obj.content);
    } else {
      handleOpenAiChunk(obj);
    }
  };

  let dataLines = [];
  const flush = () => {
    if (!dataLines.length) return;
    const data = dataLines.join('\n').trim();
    dataLines = [];
    if (!data || data === '[DONE]') return;
    try {
      handleEvent(JSON.parse(data));
    } catch {
      // A cut-off or non-JSON chunk is ignored; earlier chunks stay usable.
    }
  };
  for (const line of raw.split(/\r?\n/)) {
    if (line === '') {
      flush();
    } else if (line.startsWith('data:')) {
      dataLines.push(line.slice(5).replace(/^ /, ''));
    } else if (line.startsWith('event:') || line.startsWith(':') || line.startsWith('id:') || line.startsWith('retry:')) {
      // Event name or comment; JSON carries its own type.
    }
  }
  flush();

  if (anthropicBlocks.size) {
    const ordered = [...anthropicBlocks.entries()].sort((a, b) => a[0] - b[0]);
    for (const [, entry] of ordered) {
      if (!entry) continue;
      if (entry.type === 'thinking' && entry.thinking) {
        result.parts.push({ type: 'thinking', label: 'Thinking', text: entry.thinking });
      } else if (entry.type === 'text' && entry.text) {
        result.parts.push({ type: 'answer', label: 'Answer', text: entry.text });
      } else if (entry.type === 'tool_use') {
        const args = parseArgs(entry.argsString || '{}');
        result.parts.push(makeCallPart(entry.name || 'tool', args));
      }
    }
  } else if (text || reasoningContent || openRouterReasoning || streamCalls.size) {
    const reasoning = reasoningContent || openRouterReasoning;
    if (reasoning) result.parts.push({ type: 'thinking', label: 'Thinking', text: reasoning });
    if (text) result.parts.push({ type: 'answer', label: 'Answer', text });
    const calls = [...streamCalls.entries()].sort((a, b) => a[0] - b[0]);
    for (const [, entry] of calls) {
      result.parts.push(makeCallPart(entry.name || 'tool', parseArgs(entry.args || '{}')));
    }
  }

  const extracted = extractUsage(usageAccum);
  if (extracted) {
    result.usage = extracted;
    result.hasUsage = true;
  }
  return result;
}

function parseTimestampMs(value) {
  if (typeof value !== 'string' || !value) return NaN;
  const compact = /^(\d{4})(\d{2})(\d{2})T(\d{2})(\d{2})(\d{2})(?:\.(\d+))?Z$/.exec(value.trim());
  if (compact) {
    const frac = (compact[7] || '').padEnd(3, '0').slice(0, 3);
    return Date.UTC(
      Number(compact[1]),
      Number(compact[2]) - 1,
      Number(compact[3]),
      Number(compact[4]),
      Number(compact[5]),
      Number(compact[6]),
      Number(frac),
    );
  }
  const iso = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.(\d+))?(Z|[+-]\d{2}:\d{2})?$/.exec(value.trim());
  if (iso) {
    const frac = (iso[7] || '').padEnd(3, '0').slice(0, 3);
    let ms = Date.UTC(
      Number(iso[1]),
      Number(iso[2]) - 1,
      Number(iso[3]),
      Number(iso[4]),
      Number(iso[5]),
      Number(iso[6]),
      Number(frac),
    );
    if (iso[8] && iso[8] !== 'Z') {
      const sign = iso[8][0] === '-' ? -1 : 1;
      const oh = Number(iso[8].slice(1, 3));
      const om = Number(iso[8].slice(4, 6));
      ms -= sign * (oh * 60 + om) * 60000;
    }
    return ms;
  }
  const parsed = Date.parse(value);
  return Number.isFinite(parsed) ? parsed : NaN;
}

function parseRequestName(name) {
  const base = String(name || '').replace(/\.request\.json$/i, '');
  const match = /^(\d{8}T\d{6}(?:\.\d+)?Z)-([A-Za-z_]+)-(\d+)$/.exec(base);
  if (match) {
    const frac = match[1].includes('.') ? match[1].slice(match[1].indexOf('.') + 1, -1) : '';
    return {
      at: match[1],
      kind: match[2],
      seq: Number(match[3]),
      sortTs: match[1].slice(0, 15) + frac.padEnd(9, '0').slice(0, 9),
      time: parseTimestampMs(match[1]),
    };
  }
  const kindMatch = /-(main|summary_fork|decider)-\d+$/.exec(base);
  return {
    at: base,
    kind: kindMatch ? kindMatch[1] : 'main',
    seq: 0,
    sortTs: base,
    time: parseTimestampMs(base),
  };
}

function normalizeRequests(input) {
  let list = input;
  if (!Array.isArray(list)) list = [];
  return list
    .map((entry, index) => {
      if (!entry || typeof entry !== 'object') return null;
      const name = entry.name || entry.filename || entry.file || `request-${index}.request.json`;
      const body = entry.request ?? entry.requestText ?? entry.requestJson ?? entry.body ?? '';
      const response = entry.response ?? entry.responseText ?? entry.responseRaw ?? '';
      const info = parseRequestName(name);
      return { name, body, response, info, index };
    })
    .filter(Boolean)
    .sort((a, b) => {
      if (a.info.sortTs !== b.info.sortTs) return a.info.sortTs < b.info.sortTs ? -1 : 1;
      if (a.info.seq !== b.info.seq) return a.info.seq - b.info.seq;
      if (a.name !== b.name) return a.name < b.name ? -1 : 1;
      return a.index - b.index;
    });
}

function parseJsonLines(value) {
  if (Array.isArray(value)) {
    return value.map((item) => {
      if (typeof item === 'string') {
        try {
          return JSON.parse(item);
        } catch {
          return null;
        }
      }
      return item;
    });
  }
  if (typeof value === 'string') {
    return value
      .split(/\r?\n/)
      .filter((line) => line.trim())
      .map((line) => {
        try {
          return JSON.parse(line);
        } catch {
          return null;
        }
      });
  }
  return [];
}

function normalizeUsageRecords(input) {
  return parseJsonLines(input)
    .filter((r) => r && typeof r === 'object')
    .map((r) => ({
      time: parseTimestampMs(r.timestamp || r.at || ''),
      kind: typeof r.kind === 'string' ? r.kind : 'main',
      input: num(r.input_tokens ?? r.prompt_tokens),
      cached: num(r.cache_read_tokens ?? r.cached_tokens ?? r.cache_read_input_tokens),
      output: num(r.output_tokens ?? r.completion_tokens),
    }))
    .sort((a, b) => (a.time || 0) - (b.time || 0));
}

function normalizeEvents(input) {
  return parseJsonLines(input)
    .filter((e) => e && typeof e === 'object')
    .map((e) => ({
      time: parseTimestampMs(e.created_at || e.timestamp || e.at || ''),
      type: e.type,
      kind: e.kind,
      trigger: typeof e.trigger === 'string' ? e.trigger : null,
      raw: e,
    }))
    .filter((e) => e.type === 'context_compaction' && e.kind === 'applied')
    .sort((a, b) => (a.time || 0) - (b.time || 0));
}

function compareContexts(prevIds, currIds) {
  const counts = new Map();
  for (const id of prevIds) counts.set(id, (counts.get(id) || 0) + 1);
  const added = [];
  for (let i = 0; i < currIds.length; i++) {
    const id = currIds[i];
    const left = counts.get(id) || 0;
    if (left > 0) counts.set(id, left - 1);
    else added.push(i);
  }
  const removed = [];
  const removedPositions = [];
  for (let i = 0; i < prevIds.length; i++) {
    const id = prevIds[i];
    const left = counts.get(id) || 0;
    if (left > 0) {
      removed.push(id);
      removedPositions.push(i);
      counts.set(id, left - 1);
    }
  }
  let keptPrefix = 0;
  while (keptPrefix < prevIds.length && keptPrefix < currIds.length && prevIds[keptPrefix] === currIds[keptPrefix]) {
    keptPrefix++;
  }
  return { added, removed, removedPositions, keptPrefix };
}

export function buildTimeline(files) {
  const input = Array.isArray(files) ? { requests: files } : files || {};
  const requests = normalizeRequests(input.requests ?? input);
  const usageRecords = normalizeUsageRecords(input.usage);
  const appliedEvents = normalizeEvents(input.events);
  const store = createPartStore();
  const steps = [];
  let model = '';
  let lastSummaryN = null;
  let currentPrompt = 0;
  let prevMain = null;

  for (const req of requests) {
    let body = null;
    if (typeof req.body === 'string') {
      try {
        body = JSON.parse(req.body);
      } catch {
        body = null;
      }
    } else if (req.body && typeof req.body === 'object') {
      body = req.body;
    }
    const parsedRequest = parseRequest(body);
    if (!model && parsedRequest.model) model = parsedRequest.model;
    const parsedResponse = parseResponse(req.response);

    const partIds = [];
    for (const p of parsedRequest.parts) {
      const part = store.add(p.type, p.label, p.text);
      partIds.push(part.id);
    }
    const responseIds = [];
    for (const p of parsedResponse.parts) {
      const part = store.add(p.type, p.label, p.text);
      responseIds.push(part.id);
    }

    const step = {
      n: steps.length + 1,
      at: req.info.at,
      kind: req.info.kind,
      partIds,
      response: responseIds,
      usage: { input: 0, cached: 0, output: 0 },
      prompt: 1,
      compaction: null,
      added: [],
      removed: [],
      keptPrefix: 0,
    };
    step._time = req.info.time;
    step._hasUsage = parsedResponse.hasUsage;
    step._responseUsage = parsedResponse.usage;
    step._kind = req.info.kind;
    steps.push(step);
  }

  // Fill missing usage from usage.jsonl, matching kind and time order.
  const byKind = new Map();
  for (const rec of usageRecords) {
    if (!byKind.has(rec.kind)) byKind.set(rec.kind, []);
    byKind.get(rec.kind).push(rec);
  }
  const kindPointers = new Map();
  for (const step of steps) {
    if (!step._hasUsage) {
      const list = byKind.get(step.kind) || [];
      let ptr = kindPointers.get(step.kind) || 0;
      const time = Number.isFinite(step._time) ? step._time : Date.parse(step.at);
      // Usage is written after the response; records before this request started
      // belong to earlier requests of the same kind.
      while (ptr < list.length && Number.isFinite(list[ptr].time) && Number.isFinite(time) && list[ptr].time < time) {
        ptr++;
      }
      if (ptr < list.length) {
        const rec = list[ptr];
        step._responseUsage = { input: rec.input, cached: rec.cached, output: rec.output };
        step._hasUsage = true;
        ptr++;
      }
      kindPointers.set(step.kind, ptr);
    }
  }

  for (const step of steps) {
    let estimateTotal = 0;
    for (const id of step.partIds) {
      const p = store.get(id);
      if (p) estimateTotal += p.tokens;
    }
    const rawUsage = step._responseUsage;
    const reportedInput = rawUsage && Number.isFinite(rawUsage.input) ? rawUsage.input : 0;
    let input = reportedInput > 0 ? reportedInput : Math.round(estimateTotal);
    let cached = reportedInput > 0 && rawUsage ? Math.max(0, num(rawUsage.cached)) : 0;
    if (cached > input) cached = input;
    const output = rawUsage ? Math.max(0, num(rawUsage.output)) : 0;
    step.usage = { input, cached, output };
    step._reported = reportedInput > 0;

    if (step.kind === 'main') {
      const prevIds = prevMain ? prevMain.partIds : [];
      const cmp = compareContexts(prevIds, step.partIds);
      step.added = cmp.added;
      step.removed = cmp.removed;
      step.keptPrefix = cmp.keptPrefix;
      const isCompaction = prevMain !== null && cmp.removedPositions.some((pos) => pos < prevIds.length - 1);
      if (isCompaction) {
        let trigger = null;
        const prevTime = prevMain._time;
        const curTime = step._time;
        let best = null;
        for (const ev of appliedEvents) {
          if (!Number.isFinite(ev.time)) continue;
          const afterPrev = !Number.isFinite(prevTime) || ev.time >= prevTime;
          const beforeCur = !Number.isFinite(curTime) || ev.time <= curTime + 1000;
          if (afterPrev && beforeCur && (!best || ev.time >= best.time)) best = ev;
        }
        if (best && best.trigger) trigger = best.trigger;
        step.compaction = { summaryStep: lastSummaryN, trigger };
      } else {
        step.compaction = null;
      }
      let newTyped = 0;
      for (const pos of step.added) {
        const p = store.get(step.partIds[pos]);
        if (p && p.type === 'you') newTyped++;
      }
      if (newTyped > 0) currentPrompt += newTyped;
      if (currentPrompt < 1) currentPrompt = 1;
      step.prompt = currentPrompt;
      prevMain = step;
      lastSummaryN = null;
    } else {
      step.prompt = Math.max(1, currentPrompt);
      step.added = [];
      step.removed = [];
      step.keptPrefix = 0;
      step.compaction = null;
      if (step.kind === 'summary_fork') lastSummaryN = step.n;
    }
  }

  calibrate(steps, store);
  for (const step of steps) {
    delete step._reported;
    delete step._time;
    delete step._hasUsage;
    delete step._responseUsage;
    delete step._kind;
  }

  return {
    title: typeof input.title === 'string' && input.title ? input.title : 'Context view',
    model,
    steps,
    parts: store.toObject(),
  };
}

// Plain names for what BubblePaw adds to a chat; other kinds keep their own name.
const HARNESS_LABELS = {
  runtime_inventory: 'What is running right now',
  tool_catalog: 'Changes to the tool list',
  todo: 'Task list',
};

function harnessLabel(kind) {
  const name = kind.replace(/:\d+$/, '') || 'Added by BubblePaw';
  return HARNESS_LABELS[name] || name.replaceAll('_', ' ');
}

// Give every part one token count for the whole chat. Text is measured at four
// characters per token, but tool definitions take fewer tokens per character
// than prose. The first request is almost only tools and system prompt, so its
// reported size sets their rate; the other parts share the median rate of the
// remaining requests.
function calibrate(steps, store) {
  const main = steps.filter((step) => step.kind === 'main' && step._reported);
  if (!main.length) return;
  const sum = (ids) => ids.reduce((total, id) => total + store.get(id).tokens, 0);
  const first = new Set(main[0].partIds);
  const firstRate = main[0].usage.input / (sum(main[0].partIds) || 1);
  const rates = [];
  for (const step of main.slice(1)) {
    const others = sum(step.partIds.filter((id) => !first.has(id)));
    const known = sum(step.partIds.filter((id) => first.has(id))) * firstRate;
    if (others > 0 && step.usage.input > known) rates.push((step.usage.input - known) / others);
  }
  rates.sort((a, b) => a - b);
  const rate = rates.length ? rates[Math.floor(rates.length / 2)] : firstRate;
  for (const id of new Set(steps.flatMap((step) => step.partIds))) {
    store.get(id).tokens *= first.has(id) ? firstRate : rate;
  }
}

export const _internals = { PART_TYPES, splitSummary, parseRequest, parseResponse, parseTimestampMs };
