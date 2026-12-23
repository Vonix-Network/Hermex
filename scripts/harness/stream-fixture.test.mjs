import assert from 'node:assert/strict';
import { test } from 'node:test';
import { startStreamFixture } from './stream-fixture.mjs';

const model = 'hermex-test-stream';
const prompt = 'Verify the streaming path';
const first = 'First chunk';
const second = ' and second chunk';
const request = (base, stream) => fetch(`${base}/chat/completions`, {
  method: 'POST', headers: { 'Content-Type': 'application/json' },
  body: JSON.stringify({ model, stream, messages: [{ role: 'user', content: prompt }] }),
  signal: AbortSignal.timeout(3000),
});

test('rejects a buffered turn rather than masquerading as a streaming success', async () => {
  const fixture = await startStreamFixture({ model, prompt, first, second });
  try {
    const response = await request(fixture.baseUrl, false);
    assert.equal(response.status, 400);
    assert.match(await response.text(), /stream: true/);
    assert.equal(fixture.accepted, 0);
  } finally { await fixture.close(); }
});

test('observes the first SSE delta before allowing the second delta and terminal events', async () => {
  const fixture = await startStreamFixture({ model, prompt, first, second });
  try {
    assert.match(fixture.baseUrl, /^http:\/\/127\.0\.0\.1:\d+\/v1$/);
    const models = await fetch(`${fixture.baseUrl}/models`, { signal: AbortSignal.timeout(3000) });
    assert.equal((await models.json()).data[0].id, model);
    const response = await request(fixture.baseUrl, true);
    assert.equal(response.status, 200);
    assert.match(response.headers.get('content-type'), /^text\/event-stream/);
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let data = '';
    while (!data.includes('\n\n')) {
      const { value, done } = await reader.read();
      assert.equal(done, false);
      data += decoder.decode(value, { stream: true });
    }
    assert.match(data, /First chunk/);
    assert.doesNotMatch(data, /second chunk|\[DONE\]/);
    fixture.releaseTail();
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      data += decoder.decode(value, { stream: true });
    }
    const frames = data.trim().split('\n\n').map(line => line.slice('data: '.length));
    const chunks = frames.slice(0, -1).map(frame => JSON.parse(frame).choices[0]);
    assert.deepEqual(chunks.map(chunk => chunk.delta.content ?? ''), [first, second, '']);
    assert.equal(chunks.at(-1).finish_reason, 'stop');
    assert.equal(frames.at(-1), '[DONE]');
    assert.equal(fixture.accepted, 1);
  } finally { await fixture.close(); }
});
