import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdir, readFile, rm, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { tmpdir } from 'node:os';
import { setTimeout as pause } from 'node:timers/promises';
import { composerSendTargets, connectRenderer, renderedText, submitPrompt, waitFor } from './renderer-chat-driver.mjs';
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
const rawDebugPort = process.env.HERMEX_CDP_PORT;
if (!/^[0-9]+$/.test(rawDebugPort ?? '')) {
  throw new Error('HERMEX_CDP_PORT must be set to the fixed CDP test port (for example 9223)');
}
const fixedDebugPort = Number(rawDebugPort);
if (!Number.isInteger(fixedDebugPort) || fixedDebugPort < 1 || fixedDebugPort > 65535) {
  throw new Error(`HERMEX_CDP_PORT is not a valid TCP port: ${rawDebugPort}`);
}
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

function launch(extraEnv = {}) {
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
  await renderer.call('Emulation.setDeviceMetricsOverride', { width: 1440, height: 900, deviceScaleFactor: 1, mobile: false }).catch(() => {});
  await pause(250);
  return renderer;
}

const fixture = await startStreamFixture({ model, prompt, first, second });
const config = `_config_version: 59\nmodel:\n  provider: custom\n  default: ${model}\n  base_url: ${fixture.baseUrl}\n`;
await mkdir(profile, { recursive: true });
await mkdir(decoy, { recursive: true });
await writeFile(join(profile, 'config.yaml'), config, 'utf8');
await writeFile(join(profile, 'ui-preferences.json'), JSON.stringify({
  version: 1,
  generation: '0000000000000000',
  revision: 1,
  values: {
    'hermes.desktop.guidance.v1': JSON.stringify({ renameSplash: 'not_applicable', firstTimeSplash: 'seen' }),
  },
}), 'utf8');

let child;
let renderer;
let primaryError;
try {
  child = launch();
  renderer = await attach(fixedDebugPort, child);
  for (let step = 0; step < 4; step += 1) {
    if (!(await renderer.evaluate('Boolean(document.querySelector(\'[data-slot="discovery-splash"]\'))'))) break;
    const clicked = await renderer.evaluate(`(() => {
      const buttons = [...document.querySelectorAll('[data-slot="discovery-splash"] .discovery-welcome-action')]
        .filter(button => button.getClientRects().length && !button.disabled);
      const labelOf = button => (button.innerText || button.textContent || '').trim();
      const button = buttons.find(item => /look around|get to work|start/i.test(labelOf(item)))
        || [...buttons].reverse().find(item => !/sign up|switch back to classic/i.test(labelOf(item)))
        || buttons[0];
      if (!button) return false;
      button.click();
      return true;
    })()`);
    if (!clicked) break;
    await pause(350);
  }
  await waitFor(() => renderer.evaluate('!document.querySelector(\'[data-slot="discovery-splash"]\')'), 'first-time splash dismissed', 8000);
  console.log('PASS: packaged renderer closed first-time splash');
  for (let attempt = 0; attempt < 3; attempt += 1) {
    const closedDialog = await renderer.evaluate(`(() => {
      const button = document.querySelector('[data-slot="dialog-close-button"]');
      if (!button || !button.getClientRects().length) return false;
      button.click();
      return true;
    })()`);
    if (!closedDialog) break;
    console.log('INFO: closed a blocking dialog after onboarding');
    await pause(250);
  }
  await waitFor(() => renderer.evaluate(`Boolean(document.querySelector('[data-slot="composer-rich-input"]'))`), 'composer element', 25000);
  const composerVisible = `(() => {
    const els = [...document.querySelectorAll('[data-slot="composer-rich-input"]')];
    return els.some(el => el.getClientRects().length > 0 && (el.isContentEditable || el.tagName === 'TEXTAREA'));
  })()`;
  await pause(900);
  let visibleComposer = await renderer.evaluate(composerVisible);
  console.log(`INFO: composer visible after settle=${visibleComposer}`);
  if (!visibleComposer) {
    const newSession = await waitFor(() => renderer.evaluate(`(() => {
      const button = [...document.querySelectorAll('button.portal-new-session-main, button[aria-label="New session"]')]
        .find(element => element.getClientRects().length);
      if (button) {
        button.click();
        return { clicked: true, via: 'button', className: button.className };
      }
      const leaves = [...document.querySelectorAll('*')]
        .filter(element => element.children.length === 0 && element.getClientRects().length && (element.textContent || '').trim() === 'New session');
      const label = leaves[0];
      if (!label) return false;
      label.click();
      return { clicked: true, via: 'label', tag: label.tagName, parentTag: label.parentElement?.tagName };
    })()`), 'New session control', 8000).catch(() => null);
    console.log('INFO: New session click', JSON.stringify(newSession));
    visibleComposer = await waitFor(() => renderer.evaluate(composerVisible), 'visible chat composer after New session click', 6000).catch(() => false);
  }
  if (!visibleComposer) {
    const modN = { key: 'n', code: 'KeyN', windowsVirtualKeyCode: 78, nativeVirtualKeyCode: 78, modifiers: 2 };
    await renderer.call('Input.dispatchKeyEvent', { type: 'rawKeyDown', ...modN });
    await renderer.call('Input.dispatchKeyEvent', { type: 'keyUp', ...modN });
    visibleComposer = await waitFor(() => renderer.evaluate(composerVisible), 'visible chat composer after shortcut', 5000).catch(() => false);
  }
  if (!visibleComposer) {
    await renderer.evaluate(`window.dispatchEvent(new KeyboardEvent('keydown', { key: 'n', code: 'KeyN', ctrlKey: true, bubbles: true }))`);
    visibleComposer = await waitFor(() => renderer.evaluate(composerVisible), 'visible chat composer after DOM shortcut', 4000).catch(() => false);
  }
  if (!visibleComposer) {
    const diagnostic = await renderer.evaluate(`(() => ({
      url: location.href,
      body: document.body.innerText.slice(0, 700),
      composers: [...document.querySelectorAll('[data-slot="composer-rich-input"]')].map(el => {
        const rect = el.getBoundingClientRect();
        return { x: rect.x, y: rect.y, width: rect.width, height: rect.height, hidden: el.closest('[hidden]') !== null, display: getComputedStyle(el).display };
      }),
    }))()`);
    console.log('INFO: no visible composer diagnostic', JSON.stringify(diagnostic));
    throw new Error('No visible chat composer after opening a new session');
  }
  console.log('PASS: packaged renderer reached visible chat composer');
  for (let attempt = 0; attempt < 4; attempt += 1) {
    const dialog = await renderer.evaluate(`(() => {
      const open = [...document.querySelectorAll('[role="dialog"]')].find(node => node.getClientRects().length > 0);
      if (!open) return null;
      const close = open.querySelector('[data-slot="dialog-close-button"], button[aria-label*="close" i], button[aria-label*="dismiss" i]');
      const text = (open.innerText || '').replace(/\\s+/g, ' ').slice(0, 1200);
      if (!close || !close.getClientRects().length) return { closed: false, text };
      close.click();
      return { closed: true, text };
    })()`);
    if (!dialog) break;
    console.log('INFO: visible dialog', JSON.stringify(dialog));
    if (!dialog.closed) break;
    await pause(250);
  }
  await submitPrompt(renderer, prompt);
  await pause(1500);
  if (fixture.accepted === 0) {
    const submitted = await renderer.evaluate(`(() => {
      const editors = [...document.querySelectorAll('[data-slot="composer-rich-input"]')]
        .filter(el => el.isContentEditable || el.tagName === 'TEXTAREA');
      const editor = editors.find(el => el.getClientRects().length) || editors[0];
      const form = editor?.closest('form');
      if (!form) return false;
      form.requestSubmit();
      return true;
    })()`);
    console.log(`INFO: Enter produced no provider request; form.requestSubmit=${submitted}`);
    await waitFor(() => fixture.accepted > 0, 'provider request after form submit', 3000).catch(() => false);
  }
  if (fixture.accepted > 0) {
    const openedSession = await waitFor(() => renderer.evaluate(`(() => {
      const rows = [...document.querySelectorAll('.portal-session-row')];
      let row = rows.find(item => (item.innerText || '').includes(${JSON.stringify(prompt)}));
      if (!row) {
        const leaf = [...document.querySelectorAll('*')].find(item =>
          item.children.length === 0 && item.getClientRects().length && (item.textContent || '').includes(${JSON.stringify(prompt)}));
        row = leaf?.closest('.portal-session-row') || leaf?.closest('[role="button"], button, a') || leaf;
      }
      if (!row || !row.getClientRects().length) return false;
      row.click();
      return true;
    })()`), 'submitted session row', 4000).catch(() => false);
    console.log(`INFO: opened submitted session row=${openedSession}`);
    if (openedSession) await pause(200);
  }
  if (fixture.accepted === 0) {
    const targets = await composerSendTargets(renderer);
    console.log(`INFO: Send targets=${JSON.stringify(targets)}`);
    for (const target of targets) {
      await renderer.call('Input.dispatchMouseEvent', { type: 'mouseMoved', x: target.x, y: target.y });
      await renderer.call('Input.dispatchMouseEvent', { type: 'mousePressed', x: target.x, y: target.y, button: 'left', buttons: 1, clickCount: 1 });
      await renderer.call('Input.dispatchMouseEvent', { type: 'mouseReleased', x: target.x, y: target.y, button: 'left', buttons: 1, clickCount: 1 });
      await pause(500);
      if (fixture.accepted > 0) {
        console.log(`PASS: clicking send target ${target.index} submitted the prompt`);
        break;
      }
    }
  }
  await waitFor(() => renderedText(renderer, '[data-role="assistant"]', first), 'first streamed assistant text', 25000);
  assert.equal(await renderedText(renderer, '[data-role="assistant"]', second), false, 'second half appeared before fixture released it');
  assert.equal(fixture.accepted, 1, 'expected one streaming provider request');
  console.log('PASS: first assistant delta rendered before second provider frame');
  fixture.releaseTail();
  await waitFor(() => renderedText(renderer, '[data-role="assistant"]', full), 'full streamed assistant text', 20000);
  console.log('PASS: final streamed assistant text rendered');
  const turnIdle = await waitFor(() => renderer.evaluate(`(() => {
    const stop = document.querySelector('.portal-composer-stop, [data-slot="composer-stop"]');
    return !stop || !stop.getClientRects().length;
  })()`), 'idle composer after turn', 35000).catch(() => false);
  console.log(`INFO: composer idle after turn=${turnIdle}`);
  await pause(1000);
  const preClose = await renderer.evaluate(`(() => ({
    assistant: [...document.querySelectorAll('[data-role="assistant"]')].map(node => node.innerText),
    tail: document.body.innerText.slice(-500),
  }))()`);
  console.log('INFO: pre-close state', JSON.stringify(preClose));

  await renderer.evaluate('(window.setTimeout(() => window.hermesDesktop.windowControls.close(), 50), true)');
  await waitFor(() => child.exitCode !== null, 'clean app exit', 15000);
  assert.equal(child.exitCode, 0, `app exit code ${child.exitCode}`);
  renderer.close();
  renderer = undefined;

  child = launch();
  renderer = await attach(fixedDebugPort, child);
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
  let bodyTail = '';
  try {
    bodyTail = renderer ? await renderer.evaluate('document.body?.innerText?.slice(-1600) || ""') : '';
  } catch {}
  const rawTail = `${debugLogs.join('')}\n${bodyTail}`;
  const redactedTail = rawTail
    .replace(/access token:\s*\S+/gi, 'access token: [REDACTED]')
    .replace(/token=[^\s&]+/gi, 'token=[REDACTED]')
    .replace(/Bearer\s+[A-Za-z0-9._~+/=-]+/gi, 'Bearer [REDACTED]');
  console.error(`Provider fixture accepted: ${fixture.accepted}`);
  try {
    const tempDiagnostic = await readFile(join(tmpdir(), 'hermex-gateway-diagnostic.txt'), 'utf8');
    console.error('Gateway temp diagnostic:', tempDiagnostic.trim());
  } catch (readError) {
    if (readError.code !== 'ENOENT') console.error('Gateway temp diagnostic read error:', readError.message);
  }
  const diagnosticCandidates = [
    profile,
    join(process.env.USERPROFILE || '', '.hermex'),
    join(process.env.HOME || '', '.hermex'),
  ];
  for (const dir of [...new Set(diagnosticCandidates)]) {
    try {
      const gatewayDiagnostic = await readFile(join(dir, 'gateway-provider-diagnostic.txt'), 'utf8');
      console.error(`Gateway provider diagnostic (${dir}):`, gatewayDiagnostic.trim());
    } catch (readError) {
      if (readError.code !== 'ENOENT') console.error(`Gateway provider diagnostic read error (${dir}):`, readError.message);
    }
  }
  try {
    const profileConfig = await readFile(join(profile, 'config.yaml'), 'utf8');
    console.error('Profile config after launch:', profileConfig.replace(/access[-_ ]?token[^\n]*/gi, '[REDACTED]').trim());
  } catch (readError) {
    console.error('Profile config read after launch failed:', readError.code || readError.message);
  }
  try {
    const turnProgress = await readFile(join(profile, 'gateway-turn-progress.txt'), 'utf8');
    console.error('Gateway turn progress:', turnProgress.trim());
  } catch {}
  try {
    const { DatabaseSync } = await import('node:sqlite');
    const db = new DatabaseSync(join(profile, 'state.db'), { readOnly: true });
    console.error('DB sessions:', JSON.stringify(db.prepare('SELECT id, title, model, started_at FROM sessions').all()));
    console.error('DB messages:', JSON.stringify(db.prepare('SELECT id, session_id, role, content FROM messages ORDER BY id').all()));
    db.close();
  } catch (error) {
    console.error('DB diagnostic failed:', error.message);
  }
  console.error('Renderer diagnostic tail:', redactedTail.slice(-3000));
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
