import { createServer } from 'node:http';
import { once } from 'node:events';

export async function startStreamFixture({ model, prompt, first, second }) {
  let accepted = 0;
  let releaseTail;
  const tail = new Promise(resolve => { releaseTail = resolve; });
  const json = (response, status, value) => {
    response.writeHead(status, { 'Content-Type': 'application/json' });
    response.end(JSON.stringify(value));
  };
  const frame = (delta, finish_reason = null) => `data: ${JSON.stringify({
    id: 'chatcmpl-hermex-fixture', object: 'chat.completion.chunk', created: 1,
    model, choices: [{ index: 0, delta, finish_reason }],
  })}\n\n`;
  const server = createServer(async (request, response) => {
    if (request.method === 'GET' && request.url === '/v1/models') {
      json(response, 200, { object: 'list', data: [{ id: model, object: 'model', owned_by: 'fixture' }] });
      return;
    }
    if (request.method !== 'POST' || request.url !== '/v1/chat/completions') {
      json(response, 404, { error: { message: 'Unknown fixture route' } });
      return;
    }
    let body;
    try {
      const chunks = [];
      let size = 0;
      for await (const chunk of request) {
        size += chunk.length;
        if (size > 1024 * 1024) {
          json(response, 413, { error: { message: 'Fixture request is too large' } });
          return;
        }
        chunks.push(chunk);
      }
      body = JSON.parse(Buffer.concat(chunks).toString('utf8'));
    } catch {
      if (!response.destroyed) json(response, 400, { error: { message: 'Invalid fixture JSON' } });
      return;
    }
    if (body?.stream !== true || body.model !== model ||
        !Array.isArray(body.messages) || !body.messages.some(message => message?.role === 'user' && message.content === prompt)) {
      json(response, 400, { error: { message: 'Expected fixture model, prompt, and stream: true' } });
      return;
    }
    accepted += 1;
    response.writeHead(200, { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-cache' });
    response.write(frame({ role: 'assistant', content: first }));
    await tail;
    if (!response.destroyed) response.end(frame({ content: second }) + frame({}, 'stop') + 'data: [DONE]\n\n');
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return {
    baseUrl: `http://127.0.0.1:${server.address().port}/v1`,
    get accepted() { return accepted; },
    releaseTail,
    close() {
      releaseTail();
      return new Promise((resolve, reject) => {
        server.close(error => error ? reject(error) : resolve());
        server.closeAllConnections();
      });
    },
  };
}
