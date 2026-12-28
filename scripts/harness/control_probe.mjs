import fs from 'node:fs';
import net from 'node:net';

const target = process.argv[2];
const request = process.argv[3];
if (!target || !request) {
  console.error('usage: control_probe.mjs <readiness-json-or-endpoint> <json-request>');
  process.exit(2);
}
let endpoint = target;
if (fs.existsSync(target) && fs.statSync(target).isFile()) {
  const text = fs.readFileSync(target, 'utf8').trim();
  try {
    const parsed = JSON.parse(text);
    endpoint = parsed.control_socket || parsed.pipe || text;
  } catch {
    endpoint = text;
  }
}
const socket = net.createConnection(endpoint);
let settled = false;
const timer = setTimeout(() => finish(new Error('control probe timed out')), 8000);
function finish(error, value) {
  if (settled) return;
  settled = true;
  clearTimeout(timer);
  try { socket.destroy(); } catch {}
  if (error) {
    console.error(String(error.message || error));
    process.exit(1);
  }
  console.log(JSON.stringify(value));
  process.exit(0);
}
let buffer = '';
socket.on('connect', () => {
  socket.write(request.endsWith('\n') ? request : request + '\n');
});
socket.on('data', chunk => {
  buffer += chunk.toString('utf8');
  const index = buffer.indexOf('\n');
  if (index >= 0) {
    const line = buffer.slice(0, index);
    try { finish(null, JSON.parse(line)); }
    catch (error) { finish(error); }
  }
});
socket.on('error', error => finish(error));
socket.on('close', () => {
  if (!settled) finish(new Error(`control socket closed without a line: ${buffer.slice(0, 200)}`));
});
