import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createServer } from 'node:net';
import { mkdir, rm, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { setTimeout as pause } from 'node:timers/promises';
import { connectRenderer, renderedText, submitPrompt, waitFor } from './renderer-chat-driver.mjs';
import { startStreamFixture } from './stream-fixture.mjs';

const exe = resolve(process.argv[2]);
const profile = resolve(process.argv[3]);
const decoy = resolve(process.argv[4]);
const model = 'hermex-desktop-stream';
const prompt = 'Verify packaged desktop streaming';
const first = 'Packaged stream first half';
const second = ' — packaged stream second half';
const full = first + second;
const debugLogs = [];
const fixedDebugPort = Number(process.env.HERMEX_CDP_PORT) || 0;
const lockedCodes = new Set(['ENOTEMPTY', 'EBUSY', 'EPERM', 'EACCES']);

async function removeTempDir(dir) {
  for (let attempt = 0; attempt < 30; attempt += 1) {
    try {
      await rm(dir, { recursive: true, force: true });
      return;
    } catch (error) {
      if (!lockedCodes.has(error.code)) throw error;
      if (attempt === 29) {
        console.warn(`warning: temporary profile still locked after wait: ${dir} (${error.code})`);
        return;
      }
      await pause(100);
    }
  }
}

async function freePort() {
  if (fixedDebugPort > 0) return fixedDebugPort;
  const probe = createServer();
  await new Promise((resolve, reject) => {
    probe.once('error', reject);
    probe.listen(0, '127.0.0.1', resolve);
  });
  const port = probe.address().port;
  await new Promise((resolve, reject) => probe.close(error => error ? reject(error) : resolve()));
  return port;
}

function launch(port, extraEnv) {
  const child = spawn(exe, [], {
    env: {
      ...process.env,
      HERMEX_HOME: profile,
      HERMES_HOME: decoy,
      WEBVIEW2_USER_DATA_FOLDER: join(profile, 'webview2-test'),
      ...extraEnv,
    },
    stdio: ['ignore', 'pipe', 'pipe'],
    windowsHide: false,
  });
  child.stdout?.on('data', chunk => debugLogs.push(String(chunk).slice(-2000)));
  child.stderr?.on('data', chunk => debugLogs.push(String(chunk).slice(-2000)));
  return child;
}

async function attach(port, child) {
  let renderer;
  await waitFor(async () => {
    if (child.exitCode !== null) throw new Error(`hermex-desktop exited before debugger attach (${child.exitCode})`);
    try {
      const list = await (await fetch(`http://127.0.0.1:${port}/json/list`, { signal: AbortSignal.timeout(1500) })).json();
      const target = list.find(t => t.type === 'page' && /^(?:https?:\/\/(?:tauri\.localhost|localhost|127\.0\.0\.1)(?::\d+)?|tauri:)/i.test(t.url || ''));
      if (target) {
        renderer = await connectRenderer(port, t => t.id === target.id);
        return true;
      }
    } catch { /* debug endpoint not ready yet */ }
    return false;
  }, 'packaged WebView2 debugger page', 45000);
  await waitFor(() => renderer.evaluate('document.readyState === "complete"'), 'renderer load', 15000);
  return renderer;
}

const fixture = await startStreamFixture({ model, prompt, first, second });
const config = `_config_version: 59\nmodel:\n  provider: custom\n  default: ${model}\n  base_url: ${fixture.baseUrl}\n`;
await mkdir(profile, { recursive: true });
await mkdir(decoy, { recursive: true });
await writeFile(join(profile, 'config.yaml'), config, 'utf8');

let child;
let renderer;
let primaryError;
try {
  let port = await freePort();
  child = launch(port);
  renderer = await attach(port, child);
  await waitFor(() => renderer.evaluate(`(() => {
    const el = document.querySelector('[data-slot="composer-rich-input"]');
    return Boolean(el && (el.isContentEditable || el.tagName === 'TEXTAREA'));
  })()`), 'composer', 25000);
  console.log('PASS: packaged renderer reached chat composer');
  await submitPrompt(renderer, prompt);
  await waitFor(() => renderedText(renderer, '[data-role="assistant"]', first), 'first streamed assistant text', 25000);
  assert.equal(await renderedText(renderer, '[data-role="assistant"]', second), false, 'second half appeared before fixture released it');
  assert.equal(fixture.accepted, 1, 'expected one streaming provider request');
  console.log('PASS: first assistant delta rendered before second provider frame');
  fixture.releaseTail();
  await waitFor(() => renderedText(renderer, '[data-role="assistant"]', full), 'full streamed assistant text', 20000);
  console.log('PASS: final streamed assistant text rendered');

  await renderer.evaluate('(window.setTimeout(() => window.hermesDesktop.windowControls.close(), 50), true)');
  await waitFor(() => child.exitCode !== null, 'clean app exit', 15000);
  assert.equal(child.exitCode, 0, `app exit code ${child.exitCode}`);
  renderer.close();
  renderer = undefined;

  port = await freePort();
  child = launch(port);
  renderer = await attach(port, child);
  await waitFor(() => renderer.evaluate(`(() => {
    const rows = [...document.querySelectorAll('.portal-session-row')];
    if (!rows.length) return false;
    const match = rows.find(row => row.innerText.includes(${JSON.stringify(prompt)})) || (rows.length === 1 ? rows[0] : null);
    if (!match) return false;
    match.click();
    return true;
  })()`), 'session row after restart', 25000);
  await waitFor(() => renderedText(renderer, '[data-role="assistant"]', full), 'persisted assistant reply after restart', 25000);
  assert.equal(fixture.accepted, 1, 'restart must not make another provider request');
  console.log('PASS: packaged renderer restored persisted reply after restart without another provider turn');
} catch (error) {
  primaryError = error;
  console.error('Renderer debugging tail:', debugLogs.join('').slice(-3000));
  throw error;
} finally {
  const cleanupErrors = [];
  try { fixture.releaseTail(); } catch (error) { cleanupErrors.push(error); }
  try { renderer?.close(); } catch (error) { cleanupErrors.push(error); }
  try {
    if (child && child.exitCode === null) {
      child.kill();
      const exitTimeout = new AbortController();
      try {
        await Promise.race([new Promise(resolve => child.once('exit', resolve)), pause(3000, undefined, { signal: exitTimeout.signal }).catch(() => {})]);
      } finally {
        exitTimeout.abort();
      }
    }
  } catch (error) { cleanupErrors.push(error); }
  try { await fixture.close(); } catch (error) { cleanupErrors.push(error); }
  try { await removeTempDir(profile); } catch (error) { cleanupErrors.push(error); }
  if (cleanupErrors.length) {
    if (primaryError) console.warn('cleanup warning:', cleanupErrors.map(error => error.message).join('; '));
    else throw cleanupErrors[0];
  }
}
