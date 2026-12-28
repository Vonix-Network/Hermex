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
const events = [];
const eventWaiters = [];
let nextId = 1;
let settled = false;
const desktopPrompt = process.env.HERMEX_PROBE_PROMPT || 'hello desktop';
const socket = new WebSocket(wsUrl, ['hermes-gateway-v1', `hermes-gateway-ticket.${ticket}`]);
const timer = setTimeout(() => finish(new Error('gateway probe timed out')), 12000);

function finish(error) {
  if (settled) return;
  settled = true;
  clearTimeout(timer);
  for (const waiter of eventWaiters.splice(0)) {
    clearTimeout(waiter.timer);
    waiter.reject(new Error((error && error.message) || 'gateway probe finished before event'));
  }
  if (error) out.error = String(error.message || error);
  out.ok = !out.error;
  try { socket.close(); } catch {}
  console.log(JSON.stringify(out));
  setTimeout(() => process.exit(out.ok ? 0 : 1), 30);
}

function waitForEvent(predicate, timeoutMs = 20000) {
  const existing = events.find(predicate);
  if (existing) return Promise.resolve(existing);
  return new Promise((resolve, reject) => {
    const waiter = { predicate, resolve, reject, timer: null };
    waiter.timer = setTimeout(() => {
      const index = eventWaiters.indexOf(waiter);
      if (index >= 0) eventWaiters.splice(index, 1);
      reject(new Error('gateway event wait timed out'));
    }, timeoutMs);
    eventWaiters.push(waiter);
  });
}

function recordEvent(frame) {
  events.push(frame);
  for (const waiter of [...eventWaiters]) {
    if (!waiter.predicate(frame)) continue;
    const index = eventWaiters.indexOf(waiter);
    if (index >= 0) eventWaiters.splice(index, 1);
    clearTimeout(waiter.timer);
    waiter.resolve(frame);
  }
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
      if (method === '__session_mutations') {
        try {
          const created = await rpc('session.create', { source: 'desktop', title: 'harness-mutations', profile: 'default', cols: 96, fast: false });
          if (!created || !created.result) {
            out.results[method] = { ok: false, error: created && created.error ? created.error : 'session.create failed' };
            continue;
          }
          const sessionId = created.result.session_id || created.result.id;
          let revision = created.result.info && typeof created.result.info.revision === 'number' ? created.result.info.revision : 0;
          const operations = [
            ['rename', { title: 'Harness Renamed' }],
            ['model', { provider: 'mockcustom', model: 'mock-model-1' }],
            ['reasoning', { effort: 'high' }],
            ['workspace', { cwd: process.env.HERMEX_PROBE_WORKSPACE || '.' }],
            ['archive', { archived: true }]
          ];
          const receipts = [];
          for (let index = 0; index < operations.length; index++) {
            const [operation, payload] = operations[index];
            const result = await rpc('session.mutate', {
              session_id: sessionId,
              request_id: `harness-mutation-${index}`,
              expected_revision: revision,
              expected_generation: 0,
              operation,
              payload
            });
            if (!result || !Object.prototype.hasOwnProperty.call(result, 'result')) {
              out.results[method] = { ok: false, error: result && result.error ? result.error : `${operation} failed`, receipts };
              receipts.length = -1;
              break;
            }
            receipts.push({ operation, result: result.result });
            const next = result.result && result.result.revision;
            if (typeof next === 'number') revision = next;
          }
          if (receipts.length === -1) continue;
          const info = await rpc('session.info', { session_id: sessionId });
          const resumed = await rpc('session.resume', { session_id: sessionId });
          out.results[method] = { ok: true, result: { session_id: sessionId, receipts, info: info && info.result, resumed: resumed && resumed.result } };
        } catch (error) {
          out.results[method] = { ok: false, error: String(error && error.message || error) };
        }
        continue;
      }
      if (method === '__chat_smoke') {
        try {
          const capabilities = await rpc('client.capabilities', { server_requests: true });
          if (!capabilities || !capabilities.result) {
            out.results[method] = { ok: false, error: capabilities && capabilities.error ? capabilities.error : 'client.capabilities failed' };
            continue;
          }
          const created = await rpc('session.create', { source: 'desktop', title: 'desktop-provider-turn', profile: 'default', cols: 96, fast: false, future_client_field: true });
          if (!created || !created.result) {
            out.results[method] = { ok: false, error: created && created.error ? created.error : 'session.create failed' };
            continue;
          }
          const sessionId = created.result.session_id || created.result.id;
          const params = { session_id: sessionId, text: desktopPrompt, input_id: 'harness-desktop-1', surface: 'desktop' };
          const submitted = await rpc('prompt.submit', params);
          if (submitted && Object.prototype.hasOwnProperty.call(submitted, 'result')) {
            const admission = submitted.result;
            const terminal = await waitForEvent(frame =>
              frame.params && frame.params.type === 'message.complete' &&
              frame.params.admission_id === admission.admission_id);
            const lifecycle = events
              .filter(frame => frame.params && frame.params.admission_id === admission.admission_id)
              .map(frame => frame.params);
            const resumed = await rpc('session.resume', { session_id: sessionId });
            const since = await rpc('session.events.since', { session_id: sessionId, last_sequence: 0 });
            const replay = await rpc('prompt.submit', params);
            const rejected = await rpc('prompt.submit', { session_id: sessionId, text: '' });
            out.results[method] = { ok: true, result: {
              session_id: sessionId, admission,
              events: lifecycle,
              terminal: terminal.params,
              resumed: resumed && resumed.result,
              since: since && since.result,
              replay: replay && replay.result,
              rejected: rejected.error
            } };
          } else {
            out.results[method] = { ok: false, error: submitted && submitted.error ? submitted.error : submitted };
          }
        } catch (error) {
          out.results[method] = { ok: false, error: String(error && error.message || error) };
        }
        continue;
      }
      const reply = await rpc(
        method,
        method === 'provider.auth.refresh'
          ? { provider: 'xai-oauth' }
          : { sessionless: method.startsWith('onboarding.') || method.startsWith('shared_metrics.') || method.startsWith('free_tier.') ? true : undefined }
      );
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
    if (data && data.method === 'event') {
      recordEvent(data);
      return;
    }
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
