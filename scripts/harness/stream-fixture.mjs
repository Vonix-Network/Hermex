import { createServer } from 'node:net';
import { once } from 'node:events';

/**
 * Loopback OpenAI-compatible streaming fixture.
 *
 * Uses a raw TCP server with `allowHalfOpen` because the Rust provider sends
 * `Connection: close` and half-closes its write side right after the request
 * body. Node's HTTP server tears the response socket down on that FIN, which
 * would clip a delayed SSE stream; a raw socket keeps writing until `tail` is
 * explicitly released.
 */
export async function startStreamFixture({ model, prompt, first, second }) {
  let accepted = 0;
  let releaseTail;
  const tail = new Promise(resolve => { releaseTail = resolve; });
  const frame = (delta, finish_reason = null) => `data: ${JSON.stringify({
    id: 'chatcmpl-hermex-fixture', object: 'chat.completion.chunk', created: 1,
    model, choices: [{ index: 0, delta, finish_reason }],
  })}\n\n`;
  const statusText = status => ({ 200: 'OK', 400: 'Bad Request', 404: 'Not Found', 413: 'Payload Too Large' }[status] || 'Error');
  const respondJson = (socket, status, value) => {
    const body = Buffer.from(JSON.stringify(value));
    socket.write(`HTTP/1.1 ${status} ${statusText(status)}\r\nContent-Type: application/json\r\nContent-Length: ${body.length}\r\nConnection: close\r\n\r\n`);
    socket.end(body);
  };
  const writeChunk = (socket, text) => {
    const bytes = Buffer.from(text);
    socket.write(`${bytes.length.toString(16)}\r\n`);
    socket.write(bytes);
    socket.write('\r\n');
  };
  const sockets = new Set();
  const server = createServer({ allowHalfOpen: true }, socket => {
    sockets.add(socket);
    socket.on('close', () => sockets.delete(socket));
    socket.on('error', () => {});
    let buffer = Buffer.alloc(0);
    let handled = false;

    const handle = async () => {
      if (handled) return;
      const headEnd = buffer.indexOf('\r\n\r\n');
      if (headEnd < 0) return;
      const head = buffer.subarray(0, headEnd).toString('latin1');
      const lines = head.split('\r\n');
      const [method, rawPath] = (lines[0] || '').split(' ');
      if (!method || !rawPath) {
        handled = true;
        respondJson(socket, 400, { error: { message: 'Malformed request line' } });
        return;
      }
      const contentLengthLine = lines.find(line => /^content-length:/i.test(line));
      const contentLength = contentLengthLine ? Number(contentLengthLine.split(':').slice(1).join(':').trim()) : 0;
      if (!Number.isInteger(contentLength) || contentLength < 0 || contentLength > 1024 * 1024) {
        handled = true;
        respondJson(socket, 413, { error: { message: 'Fixture request is too large' } });
        return;
      }
      const bodyStart = headEnd + 4;
      if (buffer.length < bodyStart + contentLength) return;
      handled = true;
      const path = rawPath.split('?')[0];

      if (method === 'GET' && path === '/v1/models') {
        respondJson(socket, 200, { object: 'list', data: [{ id: model, object: 'model', owned_by: 'fixture' }] });
        return;
      }
      if (method !== 'POST' || path !== '/v1/chat/completions') {
        respondJson(socket, 404, { error: { message: 'Unknown fixture route' } });
        return;
      }

      let body;
      try {
        body = JSON.parse(buffer.subarray(bodyStart, bodyStart + contentLength).toString('utf8'));
      } catch {
        respondJson(socket, 400, { error: { message: 'Invalid fixture JSON' } });
        return;
      }
      if (body?.stream !== true || body.model !== model ||
          !Array.isArray(body.messages) || !body.messages.some(message => message?.role === 'user' && message.content === prompt)) {
        respondJson(socket, 400, { error: { message: 'Expected fixture model, prompt, and stream: true' } });
        return;
      }

      accepted += 1;
      socket.write('HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n');
      writeChunk(socket, frame({ role: 'assistant', content: first }));
      await tail;
      console.log(`stream-fixture: tail released destroyed=${socket.destroyed}`);
      if (!socket.destroyed) {
        writeChunk(socket, frame({ content: second }));
        writeChunk(socket, frame({}, 'stop'));
        writeChunk(socket, 'data: [DONE]\n\n');
        socket.write('0\r\n\r\n');
        socket.end();
        console.log('stream-fixture: tail written');
      }
    };

    socket.on('data', chunk => {
      buffer = Buffer.concat([buffer, chunk]);
      void handle();
    });
  });

  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return {
    baseUrl: `http://127.0.0.1:${server.address().port}/v1`,
    get accepted() { return accepted; },
    releaseTail,
    close() {
      releaseTail();
      for (const socket of sockets) socket.destroy();
      return new Promise((resolve, reject) => {
        server.close(error => error ? reject(error) : resolve());
      });
    },
  };
}
