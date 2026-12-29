import test from 'node:test';
import assert from 'node:assert/strict';
import { buildTimeline } from './timeline.mjs';

function request(name, body, response = '') {
  return { name, request: JSON.stringify(body), response };
}
function openaiUser(text) {
  return { model: 'test-model', messages: [{ role: 'user', content: text }] };
}
function responseJson(content, usage) {
  return JSON.stringify({
    choices: [{ message: { content } }],
    usage: usage || { prompt_tokens: 100, completion_tokens: 10 },
  });
}

test('orders requests by timestamp across two processes', () => {
  const later = request('20260101T000002.000000000Z-main-0.request.json', openaiUser('second'));
  const earlier = request('20260101T000001.000000000Z-main-0.request.json', openaiUser('first'));
  const timeline = buildTimeline({ requests: [later, earlier] });
  assert.equal(timeline.steps.length, 2);
  assert.equal(timeline.steps[0].n, 1);
  assert.equal(timeline.steps[0].at, '20260101T000001.000000000Z');
  assert.equal(timeline.steps[1].at, '20260101T000002.000000000Z');
  const firstPart = timeline.parts[timeline.steps[0].partIds[0]];
  const secondPart = timeline.parts[timeline.steps[1].partIds[0]];
  assert.equal(firstPart.text, 'first');
  assert.equal(secondPart.text, 'second');
});

test('splits a mixed typed and harness message without losing text', () => {
  const content = 'Question?\n<harness kind="todo_reminder:21">do the next step</harness>\n<harness kind="runtime">live facts</harness>';
  const timeline = buildTimeline({ requests: [request('20260101T000001.000000000Z-main-0.request.json', openaiUser(content))] });
  const step = timeline.steps[0];
  const parts = step.partIds.map((id) => timeline.parts[id]);
  assert.deepEqual(parts.map((p) => p.type), ['you', 'harness', 'harness']);
  assert.deepEqual(parts.map((p) => p.label), ['You', 'todo reminder', 'runtime']);
  assert.equal(parts.map((p) => p.text).join(''), content);
});

test('computes added, removed, keptPrefix and summary request on a compaction', () => {
  const summaryText = [
    '<harness kind="lcm_memory">',
    "## The user's standing rules",
    'Keep it short.',
    '',
    '## Earlier turns',
    '- Turn 1 (messages 1-3): first',
    '',
    '## Turn 2 (messages 4-5): second',
    'Result: done',
    'Notes: details',
    '',
    '## The running request, word for word',
    '- [id] next',
    '</harness>',
  ].join('\n');
  const step1 = request('20260101T000001.000000000Z-main-0.request.json', {
    model: 'test-model',
    messages: [
      { role: 'system', content: 'sys' },
      { role: 'user', content: 'first' },
      {
        role: 'assistant',
        content: null,
        tool_calls: [{ id: 'c1', type: 'function', function: { name: 'read', arguments: '{"path":"a.txt"}' } }],
      },
      { role: 'tool', tool_call_id: 'c1', content: 'file text' },
      { role: 'assistant', content: 'final answer' },
    ],
  });
  const summary = request(
    '20260101T000002.000000000Z-summary_fork-0.request.json',
    openaiUser('summarize this'),
    responseJson('summary body'),
  );
  const step2 = request('20260101T000003.000000000Z-main-0.request.json', {
    model: 'test-model',
    messages: [
      { role: 'system', content: 'sys' },
      { role: 'user', content: summaryText },
      { role: 'user', content: 'next' },
    ],
  });
  const timeline = buildTimeline({
    requests: [step1, summary, step2],
    events: [{ type: 'context_compaction', kind: 'applied', trigger: 'pressure', created_at: '2026-01-01T00:00:02.700Z' }],
  });
  assert.equal(timeline.steps.length, 3);
  const compacted = timeline.steps[2];
  assert.equal(compacted.n, 3);
  assert.equal(compacted.kind, 'main');
  assert.equal(compacted.keptPrefix, 1);
  assert.equal(compacted.removed.length, 4);
  assert.deepEqual(compacted.added, [1, 2, 3, 4, 5]);
  assert.ok(compacted.compaction);
  assert.equal(compacted.compaction.summaryStep, 2);
  assert.equal(compacted.compaction.trigger, 'pressure');
  const summaryParts = compacted.partIds.slice(1, 5).map((id) => timeline.parts[id]);
  assert.equal(summaryParts.length, 4);
  assert.deepEqual(
    summaryParts.map((p) => p.type),
    ['summary', 'summary', 'summary', 'summary'],
  );
  assert.deepEqual(
    summaryParts.map((p) => p.label),
    ['What the user said that still applies', 'Turn 1 (messages 1-3): first', 'Turn 2 (messages 4-5): second', 'Running request'],
  );
});

test('splits today\'s summary form by summary section', () => {
  const text = [
    '<harness kind="lcm_memory">',
    '## Summary 1 (a..b)',
    '### User messages (verbatim)',
    '- [id] hello',
    '',
    '### State & progress',
    'state one',
    '',
    '## Summary 2 (c..d)',
    '### State & progress',
    'state two',
    '',
    'History lookup: use history_read.',
    '</harness>',
  ].join('\n');
  const timeline = buildTimeline({ requests: [request('20260101T000001.000000000Z-main-0.request.json', openaiUser(text))] });
  const parts = timeline.steps[0].partIds.map((id) => timeline.parts[id]);
  assert.equal(parts.length, 2);
  assert.deepEqual(parts.map((p) => p.type), ['summary', 'summary']);
  assert.deepEqual(parts.map((p) => p.label), ['Summary 1', 'Summary 2']);
  assert.equal(parts.map((p) => p.text).join(''), text);
});

test('a part has the same token count in every request, matching the reported input', () => {
  const system = { role: 'system', content: 's'.repeat(400) };
  const chat = [{ role: 'user', content: 'u'.repeat(400) }];
  const answer = { role: 'assistant', content: 'a'.repeat(400) };
  const next = { role: 'user', content: 'n'.repeat(400) };
  const usage = (tokens) => responseJson('ok', { prompt_tokens: tokens, completion_tokens: 1 });
  const timeline = buildTimeline({
    requests: [
      request('20260101T000001.000000000Z-main-0.request.json', { messages: [system, ...chat] }, usage(100)),
      request('20260101T000002.000000000Z-main-1.request.json', { messages: [system, ...chat, answer, next] }, usage(500)),
    ],
  });
  const totals = timeline.steps.map((step) =>
    step.partIds.reduce((sum, id) => sum + timeline.parts[id].tokens, 0));
  assert.deepEqual(totals.map(Math.round), [100, 500]);
  assert.deepEqual(timeline.steps.map((step) => step.usage.input), [100, 500]);
});

test('a cut-off response does not fail', () => {
  const cutSse = [
    'data: {"choices":[{"delta":{"reasoning_content":"think"}}]}',
    '',
    'data: {"choices":[{"delta":{"content":"Hel"}}]}',
    '',
    'data: {"choices":[{"delta":{"content":"lo"',
  ].join('\n');
  const cutJson = '{"choices":[{"message":{"content":"partial';
  const timeline = buildTimeline({
    requests: [
      request('20260101T000001.000000000Z-main-0.request.json', openaiUser('one'), cutSse),
      request('20260101T000002.000000000Z-main-0.request.json', openaiUser('two'), cutJson),
    ],
  });
  assert.equal(timeline.steps.length, 2);
  const firstResponse = timeline.steps[0].response.map((id) => timeline.parts[id]);
  assert.deepEqual(
    firstResponse.map((p) => [p.type, p.text]),
    [
      ['thinking', 'think'],
      ['answer', 'Hel'],
    ],
  );
  assert.equal(timeline.steps[1].response.length, 0);
  assert.ok(timeline.steps[0].usage.input > 0);
});

test('uses usage.jsonl only for requests whose response has no usage', () => {
  const timeline = buildTimeline({
    requests: [
      request('20260101T000001.000000000Z-main-0.request.json', openaiUser('one'), responseJson('reply', { prompt_tokens: 1000, completion_tokens: 20 })),
      request('20260101T000003.000000000Z-main-0.request.json', openaiUser('two'), JSON.stringify({ choices: [{ message: { content: 'no usage here' } }] })),
    ],
    usage: [
      { timestamp: '2026-01-01T00:00:02.500Z', kind: 'main', input_tokens: 1000, cache_read_tokens: 100, output_tokens: 20 },
      { timestamp: '2026-01-01T00:00:03.500Z', kind: 'main', input_tokens: 1900, cache_read_tokens: 800, output_tokens: 30 },
      { timestamp: '2026-01-01T00:00:03.600Z', kind: 'summary_fork', input_tokens: 5000, cache_read_tokens: 0, output_tokens: 50 },
    ],
  });
  assert.deepEqual(timeline.steps[0].usage, { input: 1000, cached: 0, output: 20 });
  assert.deepEqual(timeline.steps[1].usage, { input: 1900, cached: 800, output: 30 });
});
