import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { pathToFileURL } from 'node:url';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { setTimeout as pause } from 'node:timers/promises';
import { connectRenderer, renderedText, submitPrompt, waitFor } from './renderer-chat-driver.mjs';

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

const page = `<!doctype html><title>Hermex renderer test</title>
<style>[contenteditable] { min-height: 2rem; }</style>
<div contenteditable="true" role="textbox" data-slot="composer-rich-input"><br></div>
<output id="reply"></output><script>
document.documentElement.dataset.documentId = String(performance.timeOrigin);
const editor = document.querySelector('[contenteditable]');
const reply = document.querySelector('#reply');
const saved = window.name;
if (saved) reply.textContent = saved;
editor.addEventListener('keydown', event => {
  if (event.key !== 'Enter') return;
  event.preventDefault();
  if (editor.textContent !== 'test the composer') return;
  editor.textContent = '';
  reply.textContent = 'First chunk';
  document.addEventListener('release-fixture-tail', () => {
    reply.textContent += ' and second chunk';
    window.name = reply.textContent;
  }, { once: true });
});
</script>`;

test('uses actual Chromium input and distinguishes interim, final, and reloaded text', { timeout: 60000, retries: 1 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'hermex-chromium-'));
  const fixturePath = join(dir, 'composer.html');
  await writeFile(fixturePath, page);
  const url = pathToFileURL(fixturePath).href;
  const browser = spawn(process.env.CHROME || 'google-chrome', ['--headless', '--no-first-run', '--disable-background-networking', '--no-proxy-server',
    '--disable-gpu', '--disable-dev-shm-usage', '--remote-debugging-address=127.0.0.1', '--remote-debugging-port=0', `--user-data-dir=${dir}`, url], { stdio: 'ignore' });
  const stopped = once(browser, 'exit');
  let renderer;
  let primaryError;
  try {
    const port = await waitFor(async () => {
      try { return Number((await readFile(join(dir, 'DevToolsActivePort'), 'utf8')).split('\n')[0]) || false; }
      catch (error) { if (error.code === 'ENOENT') return false; throw error; }
    }, 'disposable Chromium debug port', 30000);
    renderer = await waitFor(async () => {
      try {
        return await connectRenderer(port, target => target.url === url);
      } catch {
        return false;
      }
    }, 'renderer debugger', 15000);
    const navigation = await renderer.call('Page.navigate', { url });
    assert.equal(navigation.errorText, undefined);
    await waitFor(() => renderer.evaluate('document.readyState === "complete" && Boolean(document.documentElement.dataset.documentId)'), 'fixture document');
    assert.equal(await renderer.evaluate('document.title'), 'Hermex renderer test');
    assert.equal(await renderer.evaluate(`(() => {
      const el = document.querySelector('[contenteditable="true"]');
      if (!el) return 'missing';
      if (!el.getClientRects().length) return 'hidden';
      el.focus();
      return document.activeElement === el ? 'focused' : document.activeElement?.outerHTML;
    })()`), 'focused');
    await submitPrompt(renderer, 'test the composer');
    await waitFor(() => renderedText(renderer, '#reply', 'First chunk'), 'interim reply');
    assert.equal(await renderedText(renderer, '#reply', 'second chunk'), false);
    await renderer.evaluate("document.dispatchEvent(new Event('release-fixture-tail'))");
    await waitFor(() => renderedText(renderer, '#reply', 'First chunk and second chunk'), 'final reply');
    const previousDocument = await renderer.evaluate('document.documentElement.dataset.documentId');
    await renderer.call('Page.reload');
    await waitFor(() => renderer.evaluate(`document.readyState === 'complete' && Boolean(document.documentElement.dataset.documentId) && document.documentElement.dataset.documentId !== ${JSON.stringify(previousDocument)} && document.querySelector('#reply')?.textContent === window.name`), 'reloaded reply');
    assert.equal(await renderedText(renderer, '#reply', 'First chunk and second chunk'), true);
  } catch (error) {
    primaryError = error;
    throw error;
  } finally {
    const cleanupErrors = [];
    try { renderer?.close(); } catch (error) { cleanupErrors.push(error); }
    try {
      if (browser.exitCode === null) browser.kill();
      const exitTimeout = new AbortController();
      try {
        await Promise.race([stopped, pause(3000, undefined, { signal: exitTimeout.signal }).catch(() => {})]);
      } finally {
        exitTimeout.abort();
      }
    } catch (error) { cleanupErrors.push(error); }
    try { await removeTempDir(dir); } catch (error) { cleanupErrors.push(error); }
    if (cleanupErrors.length) {
      if (primaryError) console.warn('cleanup warning:', cleanupErrors.map(error => error.message).join('; '));
      else throw cleanupErrors[0];
    }
  }
});
