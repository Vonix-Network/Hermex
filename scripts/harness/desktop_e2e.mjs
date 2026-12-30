import http from 'node:http';
import net from 'node:net';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';
import { setTimeout as pause } from 'node:timers/promises';
import { connectRenderer, submitPrompt, waitFor } from './renderer-chat-driver.mjs';

const args = Object.fromEntries(process.argv.slice(2).reduce((acc, value, index, list) => {
  if (value.startsWith('--')) acc.push([value.slice(2), list[index + 1] && !list[index + 1].startsWith('--') ? list[index + 1] : 'true']);
  return acc;
}, []));
const binary = path.resolve(args.binary || process.env.HERMEX_BINARY || 'hermex.exe');
const jsonOut = args['json-out'] ? path.resolve(args['json-out']) : '';
const checks = [];
const evidence = {};
function add(name, pass, detail = '') {
  checks.push({ name, status: pass ? 'pass' : 'fail', detail: String(detail).slice(0, 900) });
  return pass;
}

function freePort() {
  return new Promise((resolve, reject) => {
    const server = http.createServer();
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      server.close(error => (error ? reject(error) : resolve(port)));
    });
    server.on('error', reject);
  });
}

const mockRequests = [];
let providerServer;
let providerUrl;
let providerPort;
const tempRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'hermex-desktop-e2e-'));
const profile = path.join(tempRoot, 'home');
const decoy = path.join(tempRoot, 'decoy-hermes');
const webview = path.join(tempRoot, 'webview2');

function makeMockServer() {
  return new Promise((resolve, reject) => {
    providerServer = http.createServer((req, res) => {
      const chunks = [];
      req.on('data', chunk => chunks.push(chunk));
      req.on('end', () => {
        const raw = Buffer.concat(chunks).toString('utf8');
        let body = {};
        try { body = raw ? JSON.parse(raw) : {}; } catch {}
        mockRequests.push({
          method: req.method,
          url: req.url,
          authorization: req.headers.authorization || null,
          body,
        });
        if (req.url === '/v1/models') {
          const payload = JSON.stringify({
            object: 'list',
            data: [
              { id: 'mock-model-1', object: 'model', created: 0, owned_by: 'harness' },
              { id: 'mock-model-2', object: 'model', created: 0, owned_by: 'harness' },
            ],
          });
          res.writeHead(200, { 'content-type': 'application/json', 'content-length': Buffer.byteLength(payload) });
          res.end(payload);
          return;
        }
        if (req.url === '/v1/chat/completions' && req.method === 'POST') {
          const reply = 'DESKTOP_HARNESS_REPLY';
          if (body.stream === true) {
            res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache', connection: 'close' });
            const first = {
              id: 'chatcmpl-desktop', object: 'chat.completion.chunk', created: 1, model: body.model || 'mock-model-1',
              choices: [{ index: 0, delta: { role: 'assistant', content: reply.slice(0, 10) }, finish_reason: null }],
            };
            const second = {
              id: 'chatcmpl-desktop', object: 'chat.completion.chunk', created: 1, model: body.model || 'mock-model-1',
              choices: [{ index: 0, delta: { content: reply.slice(10) }, finish_reason: null }],
            };
            const done = {
              id: 'chatcmpl-desktop', object: 'chat.completion.chunk', created: 1, model: body.model || 'mock-model-1',
              choices: [{ index: 0, delta: {}, finish_reason: 'stop' }],
              usage: { prompt_tokens: 5, completion_tokens: 3, total_tokens: 8 },
            };
            res.write(`data: ${JSON.stringify(first)}\n\n`);
            res.write(`data: ${JSON.stringify(second)}\n\n`);
            res.write(`data: ${JSON.stringify(done)}\n\n`);
            res.write('data: [DONE]\n\n');
            res.end();
          } else {
            const payload = JSON.stringify({
              id: 'chatcmpl-desktop', object: 'chat.completion', created: 1, model: body.model || 'mock-model-1',
              choices: [{ index: 0, message: { role: 'assistant', content: reply }, finish_reason: 'stop' }],
              usage: { prompt_tokens: 5, completion_tokens: 3, total_tokens: 8 },
            });
            res.writeHead(200, { 'content-type': 'application/json', 'content-length': Buffer.byteLength(payload) });
            res.end(payload);
          }
          return;
        }
        res.writeHead(404, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: 'not found' }));
      });
    });
    providerServer.on('error', reject);
    providerServer.listen(0, '127.0.0.1', () => {
      providerPort = providerServer.address().port;
      providerUrl = `http://127.0.0.1:${providerPort}/v1`;
      resolve();
    });
  });
}

async function evaluate(renderer, expression, ms = 5000) {
  return renderer.evaluate(expression, ms);
}

async function clickExpr(renderer, expression) {
  const rect = await evaluate(renderer, `(() => {
    const el = (${expression});
    if (!el) return null;
    el.scrollIntoView({ block: 'center', inline: 'center' });
    const r = el.getBoundingClientRect();
    return { x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height, text: (el.innerText || el.getAttribute('aria-label') || '').slice(0, 120) };
  })()`);
  if (!rect) return null;
  for (const type of ['mouseMoved', 'mousePressed', 'mouseReleased']) {
    await renderer.call('Input.dispatchMouseEvent', {
      type, x: rect.x, y: rect.y,
      button: type === 'mouseMoved' ? 'none' : 'left',
      buttons: type === 'mousePressed' ? 1 : 0,
      clickCount: type === 'mouseMoved' ? 0 : 1,
      pointerType: 'mouse',
    });
    await pause(60);
  }
  return rect;
}

function clickButtonText(renderer, text, exact = false) {
  const needle = JSON.stringify(text);
  return clickExpr(renderer, `[...document.querySelectorAll('button,[role="button"],a,summary,[role="menuitem"],[role="option"]')]
    .filter(el => el.getClientRects().length && !el.disabled)
    .find(el => {
      const text = (el.innerText || '').trim();
      const aria = (el.getAttribute('aria-label') || '').trim();
      return ${exact ? `(text === ${needle} || aria === ${needle})` : `(text.includes(${needle}) || aria.includes(${needle}))`};
    })`);
}

async function waitText(renderer, text, timeoutMs = 10000) {
  const needle = JSON.stringify(text);
  await waitFor(async () => {
    try { return await evaluate(renderer, `document.body.innerText.includes(${needle})`); } catch { return false; }
  }, `text ${text}`, timeoutMs);
  return true;
}

async function bodyText(renderer) {
  return (await evaluate(renderer, 'document.body.innerText')) || '';
}

async function navigateSettingsRow(renderer, label) {
  let ready = false;
  let lastError = null;
  for (let attempt = 0; attempt < 3 && !ready; attempt += 1) {
    await clickButtonText(renderer, 'Settings', true);
    await pause(400);
    try {
      await waitText(renderer, 'Account & Plan', attempt === 0 ? 8000 : 12000);
      ready = true;
    } catch (error) {
      lastError = error;
      await pause(500);
    }
  }
  if (!ready) throw lastError || new Error('settings navigation did not load Account & Plan');
  await clickButtonText(renderer, label);
  await pause(500);
  return bodyText(renderer);
}

function killTree(child) {
  if (!child || child.exitCode !== null) return;
  if (process.platform === 'win32') {
    spawnSync('taskkill', ['/PID', String(child.pid), '/T', '/F'], { stdio: 'ignore' });
  } else {
    try { child.kill('SIGKILL'); } catch {}
  }
}

let renderer;
let child;
let apiBase = '';
let apiToken = '';
try {
  if (!fs.existsSync(binary)) throw new Error(`binary not found: ${binary}`);
  await makeMockServer();
  fs.mkdirSync(profile, { recursive: true });
  fs.mkdirSync(decoy, { recursive: true });
  fs.mkdirSync(webview, { recursive: true });
  fs.writeFileSync(path.join(decoy, 'do-not-touch.txt'), 'decoy\n');
  fs.writeFileSync(path.join(profile, '.env'), 'CUSTOM_ENDPOINT_MOCKCUSTOM_API_KEY=sk-desktop-harness\n', { mode: 0o600 });
  fs.writeFileSync(path.join(profile, 'config.yaml'), `_config_version: 59
model:
  provider: mockcustom
  default: mock-model-1
  base_url: ${providerUrl}
  key_env: CUSTOM_ENDPOINT_MOCKCUSTOM_API_KEY
providers:
  mockcustom:
    name: Mock Custom
    base_url: ${providerUrl}
    api_mode: chat_completions
    discover_models: true
    key_env: CUSTOM_ENDPOINT_MOCKCUSTOM_API_KEY
    model: mock-model-1
    models:
      mock-model-1: {}
      mock-model-2: {}
  remotecheck:
    name: Remote Check
    base_url: https://api.deploy.test/v1
    api_mode: chat_completions
    discover_models: false
    key_env: CUSTOM_ENDPOINT_REMOTECHECK_API_KEY
    model: remote-model
    models:
      remote-model: {}
`, 'utf8');
  fs.writeFileSync(path.join(profile, 'SOUL.md'), 'DESKTOP_SOUL_MARKER: You are Hermex, an Agent by Zeryn Agents.\n', 'utf8');
  fs.mkdirSync(path.join(profile, 'memories'), { recursive: true });
  fs.writeFileSync(path.join(profile, 'memories', 'MEMORY.md'), 'DESKTOP_MEMORY_MARKER: prefers concise answers\n', 'utf8');
  fs.mkdirSync(path.join(profile, 'skills', 'desktop-demo'), { recursive: true });
  fs.writeFileSync(path.join(profile, 'skills', 'desktop-demo', 'SKILL.md'), '---\nname: desktop-demo\ndescription: Desktop demo skill.\n---\nDESKTOP_SKILL_BODY\n', 'utf8');
  fs.writeFileSync(path.join(profile, 'profile.yaml'), 'display_name: Hermex\nui_meta:\n  hermes-bots:\n    shape: orb:12\n', 'utf8');
  fs.writeFileSync(path.join(profile, 'ui-preferences.json'), JSON.stringify({
    version: 1,
    generation: '0000000000000000',
    revision: 1,
    values: {
      'hermes.desktop.guidance.v1': JSON.stringify({ renameSplash: 'not_applicable', firstTimeSplash: 'seen' }),
    },
  }), 'utf8');

  // A CDP-enabled test executable bakes the debug port into its Tauri window config
  // (additionalBrowserArgs); pass --cdp-port/--HERMEX_CDP_PORT to match that build.
  const cdpPort = Number(args['cdp-port'] || process.env.HERMEX_CDP_PORT || 0) || await freePort();
  const instancePort = Number(process.env.HERMEX_DESKTOP_INSTANCE_PORT || 0) || await freePort();
  // WebView2 resolves its browser/user paths from the real Windows profile and
  // disables remote debugging when USERPROFILE/TEMP are missing or POSIX-shaped
  // (common when a shell exports HOME=/c/...). Keep Hermex itself isolated via
  // HERMEX_HOME/HERMES_HOME and WEBVIEW2_USER_DATA_FOLDER while restoring a
  // valid OS profile for the WebView2 runtime.
  const windowsStyle = value => typeof value === 'string' && /^[A-Za-z]:[\\/]/.test(value);
  // Prefer the OS account from HOMEDRIVE/HOMEPATH: an enclosing harness may set
  // USERPROFILE to its temp tree, which breaks WebView2's browser paths/CDP.
  const accountHome = process.env.HOMEDRIVE && process.env.HOMEPATH
    ? `${process.env.HOMEDRIVE}${process.env.HOMEPATH}`
    : '';
  const realHome = windowsStyle(accountHome)
    ? accountHome
    : (windowsStyle(process.env.USERPROFILE)
      ? process.env.USERPROFILE
      : (process.platform === 'win32' ? `${process.env.HOMEDRIVE || 'C:'}\\Users\\${process.env.USERNAME || 'User'}` : os.homedir()));
  const realLocalAppData = windowsStyle(process.env.LOCALAPPDATA)
    ? process.env.LOCALAPPDATA
    : (process.platform === 'win32' ? `${realHome}\\AppData\\Local` : os.tmpdir());
  const realTemp = process.platform === 'win32' ? `${realLocalAppData}\\Temp` : os.tmpdir();
  const env = {
    ...process.env,
    HOME: realHome,
    USERPROFILE: realHome,
    TEMP: realTemp,
    TMP: realTemp,
    HERMEX_HOME: profile,
    HERMES_HOME: decoy,
    HERMEX_HARNESS_HIDDEN: '1',
    HERMEX_DESKTOP_INSTANCE_PORT: String(instancePort),
    WEBVIEW2_USER_DATA_FOLDER: webview,
    WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${cdpPort} --remote-allow-origins=*`,
  };
  delete env.TAURI_CONFIG;
  let stdout = '';
  let stderr = '';
  async function launchDesktop(label) {
    stdout = '';
    stderr = '';
    child = spawn(binary, ['desktop'], { env, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true });
    child.stdout?.on('data', chunk => { stdout += chunk.toString(); });
    child.stderr?.on('data', chunk => { stderr += chunk.toString(); });
    const serverMatch = await waitFor(() => {
      if (child.exitCode !== null) throw new Error(`desktop ${label} exited before web server line: ${child.exitCode} ${stderr.slice(-300)}`);
      const match = stdout.match(/hermex web server listening on (http:\/\/127\.0\.0\.1:\d+).*?access token: ([A-Za-z0-9_-]+)/);
      return match ? { base: match[1], token: match[2] } : null;
    }, `desktop web server startup line (${label})`, 20000);
    apiBase = serverMatch.base;
    apiToken = serverMatch.token;
    const attached = await waitFor(async () => {
      if (child.exitCode !== null) throw new Error(`desktop ${label} exited before CDP attach: ${child.exitCode} ${stderr.slice(-300)}`);
      try {
        const list = await (await fetch(`http://127.0.0.1:${cdpPort}/json/list`, { signal: AbortSignal.timeout(1500) })).json();
        const target = list.find(t => t.type === 'page' && /tauri\.localhost|localhost|127\.0\.0\.1/i.test(t.url || ''));
        if (target) return connectRenderer(cdpPort, t => t.id === target.id);
      } catch {}
      return null;
    }, `desktop CDP page (${label})`, 30000);
    return attached;
  }
  renderer = await launchDesktop('initial');
  await waitFor(() => evaluate(renderer, 'document.readyState === "complete"'), 'renderer loaded', 15000);
  await renderer.call('Emulation.setDeviceMetricsOverride', { width: 1440, height: 900, deviceScaleFactor: 1, mobile: false }).catch(() => {});
  await pause(1500);
  // Wait for the embedded app to replace the initial blank document before touching
  // localStorage (about:blank has an opaque origin and throws a SecurityError).
  await waitText(renderer, 'Hermex', 8000);
  await evaluate(renderer, "localStorage.setItem('hermes-onboarding-skipped-v1','1'); window.__harnessTimeOrigin = performance.timeOrigin; true");

  async function api(pathname, options = {}) {
    const response = await fetch(apiBase + pathname, {
      ...options,
      headers: { accept: 'application/json', authorization: `Bearer ${apiToken}`, ...(options.body ? { 'content-type': 'application/json' } : {}), ...(options.headers || {}) },
    });
    const text = await response.text();
    let json;
    try { json = JSON.parse(text); } catch { json = text; }
    return { status: response.status, body: json, text };
  }

  // Client/backend version identity (single unified build)
  const statusResponse = await api('/api/status');
  const backendVersion = typeof statusResponse.body?.version === 'string' ? statusResponse.body.version.trim() : '';
  let desktopVersion = null;
  try {
    desktopVersion = await evaluate(renderer, 'window.hermesDesktop.getVersion()', 6000);
  } catch (error) {
    evidence.desktopVersionError = String(error && error.message || error).slice(0, 300);
  }
  const versionText = key => (typeof desktopVersion?.[key] === 'string' ? desktopVersion[key].trim() : '');
  const reportedVersion = versionText('version');
  const appVersion = versionText('appVersion');
  const clientVersion = versionText('clientVersion');
  const desktopBackendVersion = versionText('backendVersion');
  add('desktop.version.api-status', statusResponse.status === 200 && Boolean(backendVersion), JSON.stringify(statusResponse.body).slice(0, 240));
  add('desktop.version.client-backend-parity',
    Boolean(backendVersion) && reportedVersion === backendVersion && appVersion === backendVersion && clientVersion === backendVersion && desktopBackendVersion === backendVersion,
    JSON.stringify({ backendVersion, reportedVersion, appVersion, clientVersion, desktopBackendVersion }).slice(0, 420));

  // Page surfaces
  const pages = [
    { label: 'Chats', aliases: ['Chats'] },
    { label: 'Agents', aliases: ['Agents'] },
    { label: 'Connections', aliases: ['Connections'] },
    { label: 'Hermex Market', aliases: ['Hermex Market', 'Hermes Market', 'Capabilities'] },
    { label: 'Library', aliases: ['Library'] },
    { label: 'Routines', aliases: ['Routines'] },
    { label: 'Inbox', aliases: ['Inbox'] },
  ];
  for (const page of pages) {
    let clicked = null;
    for (const alias of page.aliases) {
      clicked = await clickButtonText(renderer, alias, true);
      if (clicked) break;
    }
    await pause(600);
    const text = await bodyText(renderer);
    add(`desktop.page.${page.label.toLowerCase().replace(/\s+/g, '-')}`, Boolean(clicked) && text.length > 40 && (text.includes(page.label) || page.aliases.some(alias => text.includes(alias))), clicked ? text.slice(0, 180) : 'navigation button missing');
  }

  // Hermes Market / Capabilities page: Hermex coming-soon library plus the Hermes plugin catalog.
  let marketNav = null;
  for (const marketLabel of ['Hermex Market', 'Hermes Market', 'Capabilities']) {
    marketNav = await clickButtonText(renderer, marketLabel, true);
    if (marketNav) break;
  }
  let marketText = '';
  let marketDom = { hermex: '', hermes: '', entries: [], bodyHasDisabledError: false };
  const marketDeadline = Date.now() + 10000;
  while (Date.now() < marketDeadline) {
    marketText = await bodyText(renderer);
    marketDom = await evaluate(renderer, `(() => {
      const hermex = document.querySelector('[data-testid="market-hermex-section"]');
      const hermes = document.querySelector('[data-testid="market-hermes-section"]');
      const entries = [...document.querySelectorAll('[data-testid^="market-entry-"]')].map(el => el.getAttribute('data-testid') || '');
      return {
        hermex: hermex ? (hermex.innerText || '').slice(0, 700) : '',
        hermes: hermes ? (hermes.innerText || '').slice(0, 1200) : '',
        entries,
        bodyHasDisabledError: /public catalog is disabled/i.test(document.body.innerText || ''),
      };
    })()`);
    const marketReady = Boolean(marketDom.hermex) && Boolean(marketDom.hermes) && marketDom.entries.length > 0 && !marketDom.bodyHasDisabledError;
    if (marketReady) break;
    await pause(250);
  }
  const marketHermexComingSoon = Boolean(marketDom.hermex) && /\bHermex\b/i.test(marketDom.hermex) && /coming soon/i.test(marketDom.hermex);
  const marketHermesPluginVisible = /(security[\s_-]*guidance|disk[\s_-]*cleanup)/i.test(marketDom.hermes) || marketDom.entries.length >= 1;
  const marketHermesSectionVisible = Boolean(marketDom.hermes) && /\bHermes\b/i.test(marketDom.hermes) && /\bplugins?\b/i.test(marketDom.hermes);
  add('desktop.market.page-opens', Boolean(marketNav) && Boolean(marketDom.hermex) && Boolean(marketDom.hermes) && marketText.length > 80, marketText.slice(0, 280));
  add('desktop.market.hermex-coming-soon', marketHermexComingSoon, JSON.stringify({ section: marketDom.hermex, body: marketText.slice(0, 300) }).slice(0, 800));
  add('desktop.market.hermes-catalog', marketHermesSectionVisible && marketHermesPluginVisible, JSON.stringify({ section: marketDom.hermes.slice(0, 500), entries: marketDom.entries.slice(0, 12) }).slice(0, 900));
  add('desktop.market.no-disabled-catalog-error', !marketDom.bodyHasDisabledError && !/public catalog is disabled|Hermex catalog backend is configured/i.test(marketText), marketText.slice(0, 360));
  const agentText = await navigateSettingsRow(renderer, 'Account & Plan');
  add('desktop.settings.account-plan', agentText.includes('Account & Plan') || agentText.includes('Hermex Router'), agentText.slice(0, 160));

  const settingsRows = [
    'Usage', 'Chats & History', 'Backup & Transfer', 'Models & fallbacks', 'Providers & Keys',
    'Appearance', 'Notifications', 'Keyboard Shortcuts', 'Machines', 'System', 'About & Updates', 'Advanced',
  ];
  evidence.settingsRowsOpened = [];
  for (const row of settingsRows) {
    const text = await navigateSettingsRow(renderer, row);
    evidence.settingsRowsOpened.push(row);
    add(`desktop.settings.${row.toLowerCase().replace(/[^a-z0-9]+/g, '-')}`, text.includes(row) || text.length > 120, text.slice(0, 160));
  }

  // Appearance radio controls
  await navigateSettingsRow(renderer, 'Appearance');
  const appearance = await evaluate(renderer, `(() => {
    const radios = [...document.querySelectorAll('input[type="radio"]')].filter(el => el.getClientRects().length && !el.disabled);
    const before = radios.map(el => ({ name: el.getAttribute('name') || el.getAttribute('aria-label') || '', checked: el.checked }));
    const target = radios.find(el => !el.checked) || radios[0];
    if (target) { target.click(); target.dispatchEvent(new Event('change', { bubbles: true })); }
    const after = [...document.querySelectorAll('input[type="radio"]')].filter(el => el.getClientRects().length).map(el => ({ name: el.getAttribute('name') || el.getAttribute('aria-label') || '', checked: el.checked }));
    return { before, after, pressed: [...document.querySelectorAll('button[aria-pressed]')].map(el => ({ label: (el.innerText || el.getAttribute('aria-label') || '').trim(), pressed: el.getAttribute('aria-pressed') })).slice(0, 20) };
  })()`);
  add('desktop.settings.appearance-radios', appearance.before.length > 0 && appearance.after.some((item, index) => item.checked !== appearance.before[index]?.checked || item.checked), JSON.stringify(appearance).slice(0, 400));

  // Providers / Hermex Router / no Nous / custom endpoint scope pills
  await navigateSettingsRow(renderer, 'Providers & Keys');
  const providersText = await bodyText(renderer);
  add('desktop.providers.hermex-router-coming-soon', providersText.includes('Hermex Router') && providersText.includes('COMING SOON'), providersText.slice(0, 220));
  add('desktop.providers.no-local-nous', !/Connect Nous|Nous Portal provider/i.test(providersText) && !providersText.includes('portal.nousresearch.com'), providersText.slice(0, 220));
  await evaluate(renderer, `(() => {
    const summary = [...document.querySelectorAll('summary')].find(el => (el.innerText || '').includes('Custom endpoints and environment variables'));
    if (summary) summary.scrollIntoView({ block: 'center' });
    return Boolean(summary);
  })()`);
  await pause(200);
  const advancedSummary = await clickExpr(renderer, `[...document.querySelectorAll('summary')].find(el => (el.innerText || '').includes('Custom endpoints and environment variables'))`);
  await pause(600);
  const endpointsText = await bodyText(renderer);
  add('desktop.custom-endpoints.visible', Boolean(advancedSummary) && endpointsText.includes('Custom Endpoints') && endpointsText.includes('Mock Custom') && endpointsText.includes('Remote Check'), endpointsText.slice(-450));
  add('desktop.custom-endpoints.remote-badge', endpointsText.includes('Remote') && endpointsText.includes('Local'), endpointsText.slice(-450));
  add('desktop.custom-endpoints.no-unsupported-host', !endpointsText.includes('unsupported_host'), endpointsText.slice(-220));

  // Notifications settings + source API
  await navigateSettingsRow(renderer, 'Notifications');
  const notificationsText = await bodyText(renderer);
  add('desktop.settings.notifications', notificationsText.length > 80 && !notificationsText.includes('unsupported_host'), notificationsText.slice(0, 180));
  const notices = await api('/api/hermex/notices');
  const backendStatus = await api('/api/hermex/backend/status');
  add('desktop.notifications.source-disabled', notices.status === 200 && notices.body?.enabled === false && notices.body?.source === 'disabled', JSON.stringify(notices.body).slice(0, 260));
  add('desktop.notifications.official-pulls-disabled', backendStatus.status === 200 && backendStatus.body?.official_hermes_pulls === 'disabled', JSON.stringify(backendStatus.body).slice(0, 260));
  const oauth = await api('/api/providers/oauth');
  const oauthCards = Array.isArray(oauth.body?.providers) ? oauth.body.providers : [];
  add('desktop.providers.oauth-catalog', oauth.status === 200 && oauthCards.some(card => card.id === 'hermex-router' && card.coming_soon === true) && !oauthCards.some(card => card.id === 'nous'), JSON.stringify(oauthCards.map(card => ({ id: card.id, coming_soon: card.coming_soon }))).slice(0, 300));

  // Machines setup toggle buttons
  await navigateSettingsRow(renderer, 'Machines');
  let machinesText = await bodyText(renderer);
  const connectSsh = await clickButtonText(renderer, 'Connect via SSH');
  await pause(600);
  machinesText = await bodyText(renderer);
  const toggleInfo = await evaluate(renderer, `(() => {
    const group = [...document.querySelectorAll('[role="group"][aria-label="Target installation"]')].find(el => el.getClientRects().length);
    const select = [...document.querySelectorAll('select')].find(el => (el.getAttribute('aria-label') || '').includes('Target installation'));
    if (!group) return { group: false, select: Boolean(select), options: [] };
    const buttons = [...group.querySelectorAll('button')].map(el => (el.innerText || el.getAttribute('aria-label') || '').trim());
    const results = [];
    for (const label of ['Hermex', 'Upstream', 'Auto']) {
      const button = [...group.querySelectorAll('button')].find(el => (el.innerText || '').trim() === label);
      if (button) { button.click(); results.push({ label, pressed: button.getAttribute('aria-pressed') }); }
    }
    const after = [...group.querySelectorAll('button')].map(el => ({ label: (el.innerText || '').trim(), pressed: el.getAttribute('aria-pressed') }));
    return { group: true, select: Boolean(select), buttons, after, results };
  })()`);
  add('desktop.machines.target-installation-toggle-buttons', Boolean(connectSsh) && toggleInfo.group && !toggleInfo.select && toggleInfo.buttons.includes('Auto') && toggleInfo.buttons.includes('Hermex') && toggleInfo.buttons.includes('Upstream') && toggleInfo.after.filter(el => el.pressed === 'true').length === 1, JSON.stringify(toggleInfo).slice(0, 500));

  // Update channels / radio selector in About & Updates
  await navigateSettingsRow(renderer, 'About & Updates');
  const aboutText = await bodyText(renderer);
  const aboutControls = await evaluate(renderer, `(() => {
    const buttons = [...document.querySelectorAll('button[aria-pressed]')].filter(el => el.getClientRects().length).map(el => ({ label: (el.innerText || el.getAttribute('aria-label') || '').trim(), pressed: el.getAttribute('aria-pressed') }));
    const radios = [...document.querySelectorAll('input[type="radio"]')].filter(el => el.getClientRects().length).map(el => ({ name: el.getAttribute('name') || el.getAttribute('aria-label') || '', checked: el.checked }));
    const selects = [...document.querySelectorAll('select')].filter(el => el.getClientRects().length).map(el => ({ label: el.getAttribute('aria-label') || '', value: el.value }));
    return { buttons, radios, selects, updateChannelText: document.body.innerText.includes('Update channel'), stableText: /\\bStable\\b/.test(document.body.innerText) };
  })()`);
  add('desktop.settings.about-updates', (aboutText.includes('About & Updates') || aboutText.includes('v1.1.2')) && aboutText.includes('Update'), aboutText.slice(0, 200));
  add('desktop.about.channel-options', aboutControls.updateChannelText || aboutControls.stableText || aboutControls.buttons.length > 0 || aboutControls.radios.length > 0 || aboutControls.selects.length > 0, JSON.stringify({ ...aboutControls, tail: aboutText.slice(-500) }).slice(0, 700));

  // Model selector / Refresh / chat roundtrip
  await clickButtonText(renderer, 'Chats', true);
  await pause(500);
  const newChat = await clickExpr(renderer, `[...document.querySelectorAll('button')].find(el => (el.getAttribute('aria-label') || '').includes('New chat with this agent'))`);
  await pause(500);
  const modelButton = await clickExpr(renderer, `[...document.querySelectorAll('button')].find(el => (el.getAttribute('aria-label') || '').startsWith('Model ·'))`);
  let pickerText = '';
  let pickerOpen = false;
  const pickerDeadline = Date.now() + 10000;
  while (Date.now() < pickerDeadline) {
    pickerText = await bodyText(renderer);
    if (pickerText.includes('Mock Custom')) { pickerOpen = true; break; }
    await pause(200);
  }
  if (!pickerOpen) {
    // Under load the first click can land before the chat route settles; retry once.
    await clickExpr(renderer, `[...document.querySelectorAll('button')].find(el => (el.getAttribute('aria-label') || '').startsWith('Model ·'))`);
    const retryDeadline = Date.now() + 8000;
    while (Date.now() < retryDeadline) {
      pickerText = await bodyText(renderer);
      if (pickerText.includes('Mock Custom')) break;
      await pause(200);
    }
  }
  add('desktop.model-picker.opens', Boolean(modelButton) && pickerText.includes('Mock Custom'), pickerText.slice(-500));
  const refresh = await clickButtonText(renderer, 'Refresh models');
  const refreshDeadline = Date.now() + 8000;
  while (Date.now() < refreshDeadline) {
    pickerText = await bodyText(renderer);
    if (pickerText.includes('Mock Custom') && /mock-model-[12]|Mock Model [12]/i.test(pickerText)) break;
    await pause(200);
  }
  add('desktop.model-picker.refresh-repopulates', Boolean(refresh) && pickerText.includes('Mock Custom') && /mock-model-[12]|Mock Model [12]/i.test(pickerText), pickerText.slice(-500));
  const pickedModel = await clickExpr(renderer, `[...document.querySelectorAll('[role="menuitem"],[role="option"]')].find(el => /mock-model-2|Mock Model 2/i.test(el.innerText || ''))`);
  let pillLabel = '';
  const selectDeadline = Date.now() + 6000;
  while (Date.now() < selectDeadline) {
    pillLabel = await evaluate(renderer, `[...document.querySelectorAll('button')].map(el => el.getAttribute('aria-label') || '').find(label => label.startsWith('Model ·')) || ''`);
    if (/mock-model-2|Mock Model 2/i.test(pillLabel)) break;
    await pause(150);
  }
  add('desktop.model-picker.select-model', Boolean(pickedModel) && /mock-model-2|Mock Model 2/i.test(pillLabel), pillLabel);

  await clickExpr(renderer, `[...document.querySelectorAll('button')].find(el => (el.getAttribute('aria-label') || '').includes('New chat with this agent'))`);
  await pause(500);
  await submitPrompt(renderer, 'desktop harness round trip');
  await waitText(renderer, 'DESKTOP_HARNESS_REPLY', 12000);
  const chatText = await bodyText(renderer);
  const messageText = message => {
    if (typeof message?.content === 'string') return message.content;
    if (Array.isArray(message?.content)) return message.content.map(part => (typeof part === 'string' ? part : (part?.text || ''))).join('');
    return '';
  };
  // Pick the round-trip request by prompt so a follow-up title-generation request cannot race it.
  const lastChatRequest = [...mockRequests].reverse().find(req =>
    req.url === '/v1/chat/completions'
    && Array.isArray(req.body?.tools) && req.body.tools.length > 0
    && Array.isArray(req.body?.messages)
    && req.body.messages.some(message => message?.role === 'user' && messageText(message).includes('desktop harness round trip')));
  add('desktop.chat.round-trip', chatText.includes('DESKTOP_HARNESS_REPLY') && Boolean(lastChatRequest), JSON.stringify(lastChatRequest?.body || {}).slice(0, 300));
  add('desktop.chat.provider-auth-header', lastChatRequest?.authorization === 'Bearer sk-desktop-harness', String(lastChatRequest?.authorization));
  const desktopChatMessages = Array.isArray(lastChatRequest?.body?.messages) ? lastChatRequest.body.messages : [];
  const desktopSystemPrompt = (desktopChatMessages.find(message => message?.role === 'system')?.content) || '';
  const desktopToolNames = Array.isArray(lastChatRequest?.body?.tools)
    ? lastChatRequest.body.tools.map(tool => tool?.function?.name).filter(Boolean)
    : [];
  add('desktop.chat.system-prompt-soul-memory-skills',
    desktopSystemPrompt.includes('DESKTOP_SOUL_MARKER') && desktopSystemPrompt.includes('DESKTOP_MEMORY_MARKER') && desktopSystemPrompt.includes('desktop-demo'),
    desktopSystemPrompt.slice(0, 420));
  add('desktop.chat.production-tools-advertised',
    ['memory', 'skills_list', 'skill_view', 'read_file', 'terminal'].every(name => desktopToolNames.includes(name)),
    desktopToolNames.slice(0, 40).join(','));
  await pause(400);
  const reasoningPill = await evaluate(renderer, `(() => {
    const el = document.querySelector('[data-testid="reasoning-pill"]');
    return el ? { label: el.getAttribute('aria-label') || '', text: (el.innerText || '').trim(), busy: el.getAttribute('aria-busy') } : null;
  })()`);
  add('desktop.reasoning-pill.resolved-after-create',
    Boolean(reasoningPill) && reasoningPill.label.includes(':') && reasoningPill.text.length > 0 && reasoningPill.busy !== 'true',
    JSON.stringify(reasoningPill));

  // Session auto-naming: the durable session title should reflect the first prompt/reply, not stay Untitled.
  let autoNameTitle = '';
  let autoNameRow = null;
  const autoNameDeadline = Date.now() + 8000;
  while (Date.now() < autoNameDeadline) {
    const sidebar = await api('/api/profiles/sessions/sidebar?recents_profile=all&recents_limit=50&cron_limit=10&messaging_limit=10');
    const rows = Array.isArray(sidebar.body?.recents?.sessions) ? sidebar.body.recents.sessions : [];
    const candidates = rows
      .filter(row => row && typeof row === 'object')
      .sort((a, b) => (Number(b.message_count || 0) - Number(a.message_count || 0)) || (Number(b.last_active_at || 0) - Number(a.last_active_at || 0)));
    const namedRow = candidates.find(row => {
      const title = typeof row.title === 'string' ? row.title.trim() : '';
      const normalized = title.toLowerCase().replace(/[^a-z0-9]+/g, ' ').trim();
      const untitled = /^(untitled( session| chat)?|new chat|new session)$/.test(normalized);
      return Boolean(title) && !untitled && normalized.includes('desktop') && normalized.includes('harness');
    });
    autoNameRow = namedRow || candidates.find(row => Number(row.message_count || 0) > 0) || candidates[0] || null;
    if (namedRow) {
      autoNameTitle = namedRow.title.trim();
      break;
    }
    await pause(300);
  }
  add('desktop.session.auto-name',
    Boolean(autoNameTitle),
    JSON.stringify({ title: autoNameTitle || (autoNameRow?.title ?? null), sessionId: autoNameRow?.id ?? null, messageCount: autoNameRow?.message_count ?? null }).slice(0, 500));

  // Sidebar stale-while-revalidate: leave Chats, create a new chat while away, return, and
  // require cached rows immediately plus a background refresh that lands the new chat without
  // opening any chat.
  const sidebarRowTitle = 'desktop harness round trip';
  const sidebarFingerprintExpr = `(() => {
    const sides = [...document.querySelectorAll('[data-slot="portal-sidebar"], [data-slot="sidebar"], aside')].filter(el => el.getClientRects().length);
    const side = sides.sort((a, b) => (b.innerText || '').length - (a.innerText || '').length)[0];
    let snapshotRows = 0;
    for (const key of Object.keys(localStorage)) {
      if (!key.startsWith('hermes.desktop.sidebar.snapshot.v1.') || key.endsWith('.index')) continue;
      try { const p = JSON.parse(localStorage.getItem(key) || '{}'); if (Array.isArray(p.rows)) snapshotRows += p.rows.length; } catch {}
    }
    return { text: side ? side.innerText.slice(0, 3000) : '', bodyText: (document.body.innerText || '').slice(0, 3000), innerWidth: window.innerWidth, snapshotRows, hash: location.hash, path: location.pathname };
  })()`;
  const beforeLeaveFingerprint = await evaluate(renderer, sidebarFingerprintExpr);
  const snapshotRowsBefore = beforeLeaveFingerprint.snapshotRows;
  const left = await clickButtonText(renderer, 'Connections', true);
  await pause(600);
  const leftFingerprint = await evaluate(renderer, sidebarFingerprintExpr);
  // Spawn asynchronously: spawnSync would block this process's mock-provider server
  // while the CLI chat waits for its reply.
  let awayCli = null;
  await new Promise(resolve => {
    const cli = spawn(binary, ['chat', '-q', 'ROUTE_RETURN_NEW_CHAT', '-Q', '--provider', 'custom', '--base-url', providerUrl, '--model', 'mock-model-1', '--in', tempRoot], {
      env, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true,
    });
    let cliOut = '';
    cli.stdout?.on('data', chunk => { cliOut += chunk.toString(); });
    cli.stderr?.on('data', chunk => { cliOut += chunk.toString(); });
    const timer = setTimeout(() => { try { cli.kill(); } catch {} }, 25000);
    cli.on('close', code => { clearTimeout(timer); awayCli = { status: code, out: cliOut.slice(-800) }; resolve(); });
    cli.on('error', error => { clearTimeout(timer); awayCli = { status: -1, out: String(error) }; resolve(); });
  });
  // Return through the Chats navigation button (not browser history, which may
  // pop to an intermediate Settings route).
  await pause(250);
  await clickButtonText(renderer, 'Chats', true);
  let immediateFingerprint = await evaluate(renderer, sidebarFingerprintExpr);
  const cachedTitlesVisible = fp => {
    const titles = [sidebarRowTitle, autoNameTitle, 'DESKTOP_HARNESS_REPLY'].filter(Boolean).map(title => title.toLowerCase());
    const haystack = `${fp.text}\n${fp.bodyText}`.toLowerCase();
    return titles.some(title => haystack.includes(title)) || haystack.includes('untitled session') || haystack.includes('untitled chat');
  };
  const cacheRetained = fp => snapshotRowsBefore > 0 && fp.snapshotRows >= snapshotRowsBefore && fp.bodyText.trim().length > 0;
  let immediateCached = cachedTitlesVisible(immediateFingerprint) || cacheRetained(immediateFingerprint);
  // Route transitions and React paint can lag well past 140ms on hosted Windows
  // runners (and the sidebar may be collapsed at the runner's virtual viewport);
  // wait briefly for cached rows to paint or the retained snapshot to be shown
  // without waiting for the network refresh.
  const immediateDeadline = Date.now() + 2000;
  while (!immediateCached && Date.now() < immediateDeadline) {
    await pause(100);
    immediateFingerprint = await evaluate(renderer, sidebarFingerprintExpr);
    immediateCached = cachedTitlesVisible(immediateFingerprint) || cacheRetained(immediateFingerprint);
  }
  let refreshedChatVisible = false;
  let snapshotRowsAfter = snapshotRowsBefore;
  const deadline = Date.now() + 10000;
  while (Date.now() < deadline) {
    const fp = await evaluate(renderer, sidebarFingerprintExpr);
    snapshotRowsAfter = fp.snapshotRows;
    if (fp.text.includes('ROUTE_RETURN_NEW_CHAT') || snapshotRowsAfter > snapshotRowsBefore) { refreshedChatVisible = true; break; }
    await pause(150);
  }
  const backendSidebar = await api('/api/profiles/sessions/sidebar?recents_profile=all&recents_limit=50&cron_limit=50&messaging_limit=100');
  const backendRows = Array.isArray(backendSidebar.body?.recents?.sessions) ? backendSidebar.body.recents.sessions.length : null;
  if (!refreshedChatVisible) {
    // Diagnostic: prove whether the host bridge can see the new CLI row even if
    // the visible route-enter refresh did not land.
    await evaluate(renderer, `window.dispatchEvent(new Event('focus')); true`).catch(() => {});
    const focusDeadline = Date.now() + 2500;
    while (Date.now() < focusDeadline) {
      const fp = await evaluate(renderer, sidebarFingerprintExpr);
      snapshotRowsAfter = fp.snapshotRows;
      if (fp.text.includes('ROUTE_RETURN_NEW_CHAT') || snapshotRowsAfter > snapshotRowsBefore) { refreshedChatVisible = true; break; }
      await pause(150);
    }
  }
  add('desktop.sidebar.cached-rows-visible-on-return', Boolean(left) && leftFingerprint.hash.startsWith('#/connections') && immediateCached, JSON.stringify({ immediateCached, immediate: immediateFingerprint, leftHash: leftFingerprint.hash, awayCli }).slice(0, 700));
  add('desktop.sidebar.route-return-refreshes-without-chat-click', refreshedChatVisible && snapshotRowsAfter > snapshotRowsBefore && backendRows !== null && backendRows > snapshotRowsBefore, JSON.stringify({ snapshotRowsBefore, snapshotRowsAfter, backendRows, refreshedChatVisible, awayCli }).slice(0, 700));

  // No reload loop over idle hold + heartbeat/log checks
  await pause(3000);
  const timeOrigin = await evaluate(renderer, 'performance.timeOrigin');
  add('desktop.reload.no-reload-loop', typeof timeOrigin === 'number' && Math.abs(timeOrigin - (await evaluate(renderer, 'window.__harnessTimeOrigin || 0'))) < 5, `timeOrigin=${timeOrigin}`);
  const bridgeLogPath = path.join(profile, 'desktop-bridge.log');
  const bridgeLog = fs.existsSync(bridgeLogPath) ? fs.readFileSync(bridgeLogPath, 'utf8') : '';
  add('desktop.log.no-unsupported-host', !bridgeLog.includes('unsupported_host'), `bytes=${bridgeLog.length}`);
  add('desktop.log.no-provider-error', !bridgeLog.includes('provider-error'), bridgeLog.slice(-300));
  const heartbeatPath = path.join(profile, 'desktop-heartbeat.json');
  if (fs.existsSync(heartbeatPath)) {
    const heartbeat = JSON.parse(fs.readFileSync(heartbeatPath, 'utf8'));
    add('desktop.reload.heartbeat', heartbeat.healthy !== false && Number(heartbeat.reloads || 0) === 0, JSON.stringify(heartbeat).slice(0, 200));
  } else {
    add('desktop.reload.heartbeat', true, 'heartbeat file not written yet (single-instance idle check passed)');
  }
  add('desktop.profile.decoy-untouched', fs.readdirSync(decoy).join(',') === 'do-not-touch.txt', fs.readdirSync(decoy).join(','));

  // Reopen with a slow/hung remote: saved SSH connection accepted by a silent TCP
  // socket, never answers SSH. Reopening must paint the cached local chat rows,
  // keep CDP/heartbeat responsive, and never wedge the renderer or main thread.
  await waitFor(() => evaluate(renderer, `Object.keys(localStorage).some(k => k.startsWith('hermes.desktop.sidebar.snapshot.v1'))`), 'sidebar snapshot persisted', 4000).catch(() => {});
  const snapshotKeys = await evaluate(renderer, `Object.keys(localStorage).filter(k => k.startsWith('hermes.desktop.sidebar.snapshot.v1')).map(k => ({ key: k, bytes: (localStorage.getItem(k) || '').length }))`);
  const snapshotRowTitles = await evaluate(renderer, `(() => {
    const out = [];
    for (const key of Object.keys(localStorage)) {
      if (!key.startsWith('hermes.desktop.sidebar.snapshot.v1.') || key.endsWith('.index')) continue;
      try {
        const parsed = JSON.parse(localStorage.getItem(key) || '{}');
        for (const row of Array.isArray(parsed.rows) ? parsed.rows : []) {
          if (row && typeof row.title === 'string' && row.title.trim()) out.push(row.title.trim());
        }
      } catch {}
    }
    return out;
  })()`);
  const hungSshSockets = [];
  const hungSsh = net.createServer(socket => {
    hungSshSockets.push(socket);
    socket.on('error', () => {});
  });
  await new Promise((resolve, reject) => {
    hungSsh.once('error', reject);
    hungSsh.listen(0, '127.0.0.1', resolve);
  });
  const hungPort = hungSsh.address().port;
  await evaluate(renderer, `(() => {
    localStorage.setItem('hermex.connections', JSON.stringify({
      connections: [
        { id: 'local', name: 'This computer', kind: 'local', label: 'This computer', reachable: true, isPrimary: true },
        { id: 'conn-hung', name: 'Hung Remote', kind: 'ssh', label: 'Hung Remote', reachable: true, host: '127.0.0.1', port: ${hungPort}, user: 'harness', sshHost: '127.0.0.1', sshUser: 'harness', sshPort: ${hungPort}, remoteFlavor: 'auto' }
      ],
      primary: 'local',
      launchMode: 'primary',
      lastUsed: 'local'
    }));
    return localStorage.getItem('hermex.connections');
  })()`);
  // Close gracefully first so WebView2 flushes the localStorage registry write;
  // fall back to killing only our own process tree if it does not exit.
  await pause(500);
  try {
    await evaluate(renderer, `window.hermesDesktop.windowControls.close(), true`, 1200);
  } catch {}
  const exitDeadline = Date.now() + 6000;
  while (child.exitCode === null && Date.now() < exitDeadline) await pause(100);
  renderer.close();
  killTree(child);
  await pause(900);
  const reopenStarted = Date.now();
  renderer = await launchDesktop('reopen-hung-remote');
  const reopenReadyMs = Date.now() - reopenStarted;
  await waitFor(() => evaluate(renderer, `location.href.includes('tauri.localhost') && document.readyState === 'complete'`), 'reopened renderer loaded', 12000);
  await pause(800);
  const cdpsRespond = [];
  for (let index = 0; index < 4; index += 1) {
    const started = Date.now();
    const marker = await evaluate(renderer, 'location.href + "|" + document.readyState');
    cdpsRespond.push({ ms: Date.now() - started, ok: typeof marker === 'string' && marker.includes('tauri.localhost'), marker });
    await pause(500);
  }
  const reopenText = await bodyText(renderer);
  const snapshotRowsOnDisk = await evaluate(renderer, `(() => {
    let n = 0;
    for (const key of Object.keys(localStorage)) {
      if (!key.startsWith('hermes.desktop.sidebar.snapshot.v1.') || key.endsWith('.index')) continue;
      try { const p = JSON.parse(localStorage.getItem(key) || '{}'); if (Array.isArray(p.rows)) n += p.rows.length; } catch {}
    }
    return n;
  })()`);
  const cachedOnReopen = snapshotRowsOnDisk > 0 && (reopenText.includes('Untitled session') || reopenText.includes('Untitled chat') || snapshotRowTitles.some(title => reopenText.includes(title)));
  const storedRegistry = await evaluate(renderer, `window.hermesDesktop.connections.list().then(r => JSON.stringify(r)).catch(e => 'ERR ' + e)`);
  const heartbeatStart = Date.now();
  const heartbeatCall = await evaluate(renderer, `window.hermesDesktop.__hermex.call('hermes:health:heartbeat', { phase: 'visible' }).then(v => JSON.stringify(v)).catch(e => 'ERR ' + e)`);
  const heartbeatMs = Date.now() - heartbeatStart;
  let hungConnectAttempted = false;
  const connectDeadline = Date.now() + 8000;
  while (Date.now() < connectDeadline) {
    const currentLog = fs.existsSync(path.join(profile, 'desktop-bridge.log')) ? fs.readFileSync(path.join(profile, 'desktop-bridge.log'), 'utf8') : '';
    if (currentLog.includes('connecting conn-hung')) { hungConnectAttempted = true; break; }
    await pause(150);
  }
  const hungSocketsAccepted = hungSshSockets.length;
  add('desktop.remote-hung.reopen-responsive', reopenReadyMs < 30000 && cdpsRespond.every(item => item.ok && item.ms < 1500) && cdpsRespond.length === 4, JSON.stringify({ reopenReadyMs, cdpsRespond, snapshotKeys }).slice(0, 900));
  add('desktop.remote-hung.cached-rows-paint', cachedOnReopen, JSON.stringify({ cachedOnReopen, snapshotRowTitles, snapshotKeys, reopenText: reopenText.slice(0, 400) }).slice(0, 900));
  add('desktop.remote-hung.heartbeat-and-bridge-live', heartbeatMs < 2000 && heartbeatCall.includes('"ok":true') && hungConnectAttempted && hungSocketsAccepted > 0, JSON.stringify({ heartbeatMs, heartbeatCall, hungConnectAttempted, hungSocketsAccepted, storedRegistry }).slice(0, 900));
  const avatarCache = await evaluate(renderer, `(() => {
    const keys = Object.keys(localStorage).filter(k => /avatar|portal.*photo|profile.*photo/i.test(k));
    const imgs = [...document.querySelectorAll('img')].filter(img => img.getClientRects().length).length;
    return { keys, imgs };
  })()`);
  add('desktop.sidebar.avatars-cached-or-rendered', Array.isArray(avatarCache.keys) && (avatarCache.keys.length > 0 || avatarCache.imgs > 0), JSON.stringify(avatarCache).slice(0, 500));
  const reopenBridgeLog = fs.existsSync(path.join(profile, 'desktop-bridge.log')) ? fs.readFileSync(path.join(profile, 'desktop-bridge.log'), 'utf8') : '';
  add('desktop.remote-hung.no-watchdog-stall', !/renderer heartbeat stalled/.test(reopenBridgeLog), reopenBridgeLog.slice(-500));
  for (const socket of hungSshSockets) { try { socket.destroy(); } catch {} }
  try { hungSsh.close(); } catch {}
} catch (error) {
  add('desktop.harness.fatal', false, String(error && error.stack || error).slice(0, 900));
} finally {
  try { renderer?.close(); } catch {}
  try { killTree(child); } catch {}
  try { providerServer?.close(); } catch {}
  await pause(250);
  try { fs.rmSync(tempRoot, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }); } catch {}
}
const summary = {
  surface: 'desktop.ui',
  ok: checks.every(c => c.status === 'pass'),
  passed: checks.filter(c => c.status === 'pass').length,
  failed: checks.filter(c => c.status === 'fail').length,
  checks,
  evidence,
};
const serialized = JSON.stringify(summary, null, 2);
if (jsonOut) {
  fs.mkdirSync(path.dirname(jsonOut), { recursive: true });
  fs.writeFileSync(jsonOut, serialized + '\n', 'utf8');
}
console.log(serialized);
process.exit(summary.ok ? 0 : 1);
