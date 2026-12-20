#!/usr/bin/env node
// Hermex gateway WebSocket JSON-RPC contract probe.
// Usage: node gateway_probe.mjs ws://127.0.0.1:PORT/api/ws TICKET method1 method2 ...
// Prints one JSON line: { ok, results: { method: { ok, result|error } }, error? }
const [, , wsUrl, ticket, ...methods] = process.argv;
if (!wsUrl || !ticket || methods.length === 0) {
  console.log(JSON.stringify({ ok: false, error: 'usage: gateway_probe.mjs wsUrl ticket method...' }));
  process.exit(2);
}
const out = { ok: false, results: {} };
const pending = new Map();
let nextId = 1;
let settled = false;
const socket = new WebSocket(wsUrl, ['hermes-gateway-v1', `hermes-gateway-ticket.${ticket}`]);
const timer = setTimeout(() => finish(new Error('gateway probe timed out')), 12000);

function finish(error) {
  if (settled) return;
  settled = true;
  clearTimeout(timer);
  if (error) out.error = String(error.message || error);
  out.ok = !out.error;
  try { socket.close(); } catch {}
  console.log(JSON.stringify(out));
  setTimeout(() => process.exit(out.ok ? 0 : 1), 30);
}

function rpc(method, params = {}) {
  return new Promise((resolve) => {
    const id = nextId++;
    pending.set(id, resolve);
    socket.send(JSON.stringify({ jsonrpc: '2.0', id, method, params }));
  });
}

socket.addEventListener('open', async () => {
  try {
    for (const method of methods) {
      if (method === '__chat_smoke') {
        try {
          const created = await rpc('session.create', { source: 'desktop', profile: 'default', cols: 96, fast: false, future_client_field: true });
          if (!created || !created.result) {
            out.results[method] = { ok: false, error: created && created.error ? created.error : 'session.create failed' };
            continue;
          }
          const sessionId = created.result.session_id || created.result.id;
          const params = { session_id: sessionId, text: 'hello', input_id: 'harness-input-1', surface: 'desktop' };
          const submitted = await rpc('prompt.submit', params);
          if (submitted && Object.prototype.hasOwnProperty.call(submitted, 'result')) {
            const replay = await rpc('prompt.submit', params);
            const rejected = await rpc('prompt.submit', { session_id: sessionId, text: '' });
            out.results[method] = { ok: true, result: {
              session_id: sessionId, admission: submitted.result, replay: replay.result, rejected: rejected.error
            } };
          } else {
            out.results[method] = { ok: false, error: submitted && submitted.error ? submitted.error : submitted };
          }
        } catch (error) {
          out.results[method] = { ok: false, error: String(error && error.message || error) };
        }
        continue;
      }
      const reply = await rpc(method, { sessionless: method.startsWith('onboarding.') || method.startsWith('shared_metrics.') || method.startsWith('free_tier.') ? true : undefined });
      if (reply && Object.prototype.hasOwnProperty.call(reply, 'result')) {
        out.results[method] = { ok: true, result: reply.result };
      } else {
        out.results[method] = { ok: false, error: reply && reply.error ? reply.error : reply };
      }
    }
    finish();
  } catch (error) {
    finish(error);
  }
});
socket.addEventListener('message', event => {
  try {
    const data = JSON.parse(typeof event.data === 'string' ? event.data : String(event.data));
    if (data && typeof data.id === 'number' && pending.has(data.id)) {
      if (data.jsonrpc !== '2.0' || Object.hasOwn(data, 'result') === Object.hasOwn(data, 'error')) {
        finish(new Error('invalid JSON-RPC response envelope'));
        return;
      }
      const resolve = pending.get(data.id);
      pending.delete(data.id);
      resolve(data);
    }
  } catch (error) {
    finish(error);
  }
});
socket.addEventListener('error', () => finish(new Error('gateway websocket error')));
socket.addEventListener('close', () => {
  if (!settled) finish(new Error('gateway websocket closed before responses'));
});
