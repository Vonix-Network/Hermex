import { setTimeout as pause } from 'node:timers/promises';

export async function waitFor(read, label, timeoutMs = 8000) {
  const end = Date.now() + timeoutMs;
  while (Date.now() < end) {
    const result = await read();
    if (result) return result;
    await pause(50);
  }
  throw new Error(`Timed out waiting for ${label}`);
}

export async function connectRenderer(port, selectTarget) {
  const authority = `127.0.0.1:${port}`;
  const targets = await (await fetch(`http://${authority}/json/list`, { signal: AbortSignal.timeout(3000) })).json();
  const pages = targets.filter(target => target.type === 'page' && selectTarget(target));
  if (pages.length !== 1) throw new Error(`Expected one matching renderer page, found ${pages.length}`);
  const endpoint = new URL(pages[0].webSocketDebuggerUrl);
  if (endpoint.protocol !== 'ws:' || endpoint.host !== authority) throw new Error('Expected a loopback renderer debugger');
  const socket = new WebSocket(endpoint);
  let seq = 0;
  const pending = new Map();
  function rejectPending() {
    for (const request of pending.values()) request.reject(new Error('Renderer debugger disconnected'));
    pending.clear();
  }
  socket.addEventListener('close', rejectPending);
  socket.addEventListener('message', event => {
    const message = JSON.parse(event.data);
    const request = pending.get(message.id);
    if (!request) return;
    pending.delete(message.id);
    if (message.error) request.reject(new Error(message.error.message));
    else request.resolve(message.result);
  });
  await new Promise((resolve, reject) => {
    const opened = () => resolve();
    const failed = () => reject(new Error('Could not open renderer debugger'));
    socket.addEventListener('open', opened, { once: true });
    socket.addEventListener('error', failed, { once: true });
    const timer = setTimeout(() => { socket.close(); reject(new Error('Renderer debugger open timed out')); }, 3000);
    socket.addEventListener('open', () => clearTimeout(timer), { once: true });
    socket.addEventListener('error', () => clearTimeout(timer), { once: true });
  });
  function call(method, params = {}) {
    if (socket.readyState !== WebSocket.OPEN) throw new Error('Renderer debugger is not open');
    return new Promise((resolve, reject) => {
      const id = ++seq;
      const timer = setTimeout(() => {
        pending.delete(id);
        reject(new Error(`Renderer debugger command timed out: ${method}`));
      }, 3500);
      pending.set(id, {
        resolve(value) { clearTimeout(timer); resolve(value); },
        reject(error) { clearTimeout(timer); reject(error); },
      });
      try { socket.send(JSON.stringify({ id, method, params })); }
      catch (error) { pending.get(id).reject(error); pending.delete(id); }
    });
  }
  async function evaluate(expression) {
    const response = await call('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true });
    if (response.exceptionDetails) throw new Error('Renderer expression raised an exception');
    return response.result.value;
  }
  return { call, evaluate, close: () => socket.close() };
}

export async function submitPrompt(renderer, prompt, selector = '[data-slot="composer-rich-input"]') {
  for (let attempt = 0; attempt < 3; attempt += 1) {
    const closed = await renderer.evaluate(`(() => {
      let count = 0;
      const active = document.activeElement;
      if (active && active.getAttribute('data-slot') === 'dialog-close-button') {
        active.click();
        count += 1;
      }
      for (const button of document.querySelectorAll('[data-slot="dialog-close-button"]')) {
        button.click();
        count += 1;
      }
      return count;
    })()`);
    await pause(180);
    if (!closed) {
      const dialogs = await renderer.evaluate(`document.querySelectorAll('[role="dialog"]').length`);
      if (!dialogs) break;
    }
  }
  let target;
  await renderer.call('Page.bringToFront').catch(() => {});
  try {
    target = await waitFor(() => renderer.evaluate(`(() => {
      const candidates = [...document.querySelectorAll(${JSON.stringify(selector)})]
        .filter(candidate => candidate.isContentEditable || candidate.tagName === 'TEXTAREA');
      const el = candidates.find(candidate => candidate.getClientRects().length) || candidates[0];
      if (!el || !el.getClientRects().length) return false;
      window.__hermexComposerTarget = el;
      const rect = el.getBoundingClientRect();
      return { x: Math.round(rect.left + rect.width / 2), y: Math.round(rect.top + rect.height / 2) };
    })()`), 'visible chat composer');
    for (let attempt = 0; attempt < 3; attempt += 1) {
      if (await renderer.evaluate('document.activeElement === window.__hermexComposerTarget')) break;
      await renderer.evaluate(`(() => {
        const el = window.__hermexComposerTarget;
        if (!el) return false;
        let node = el;
        while (node) {
          if (node.hasAttribute?.('inert')) node.removeAttribute('inert');
          node = node.parentElement;
        }
        el.focus();
        return document.activeElement === el;
      })()`);
      await pause(150);
      if (await renderer.evaluate('document.activeElement === window.__hermexComposerTarget')) break;
      await renderer.evaluate(`(() => {
        const el = window.__hermexComposerTarget;
        if (!el) return false;
        el.click();
        el.focus();
        return document.activeElement === el;
      })()`);
      await pause(100);
    }
    if (!(await renderer.evaluate('document.activeElement === window.__hermexComposerTarget'))) {
      const diag = await renderer.evaluate(`(() => {
        const chain = [];
        let node = window.__hermexComposerTarget;
        for (let index = 0; index < 8 && node; index += 1) {
          chain.push({
            tag: node.tagName,
            slot: node.getAttribute?.('data-slot'),
            inert: node.hasAttribute?.('inert'),
            ariaHidden: node.getAttribute?.('aria-hidden'),
            pointerEvents: getComputedStyle(node).pointerEvents,
          });
          node = node.parentElement;
        }
        return { activeTag: document.activeElement?.tagName, hasFocus: document.hasFocus(), chain };
      })()`);
      throw new Error(`chat composer did not focus: ${JSON.stringify(diag)}`);
    }
  } catch (error) {
    const diag = await renderer.evaluate(`(() => ({
      active: document.activeElement?.outerHTML?.slice(0, 300) || '',
      dialogs: [...document.querySelectorAll('[role="dialog"]')].map(node => node.outerHTML.slice(0, 300)),
    }))()`);
    throw new Error(`${error.message}; ${JSON.stringify(diag)}`);
  }
  await pause(120);
  await renderer.call('Input.insertText', { text: prompt });
  const readTyped = `(() => {
    const el = window.__hermexComposerTarget;
    if (!el) return '';
    return (el.tagName === 'TEXTAREA' ? el.value : el.textContent) || '';
  })()`;
  let typed = await renderer.evaluate(readTyped);
  if (!typed.includes(prompt)) {
    await renderer.evaluate(`(() => {
      const el = window.__hermexComposerTarget;
      if (!el) return false;
      el.focus();
      return true;
    })()`);
    await renderer.call('Input.insertText', { text: prompt });
    typed = await renderer.evaluate(readTyped);
  }
  if (!typed.includes(prompt)) {
    const fallback = await renderer.evaluate(`(() => {
      const el = window.__hermexComposerTarget;
      if (!el) return { inserted: false, text: '' };
      el.focus();
      const inserted = document.execCommand('insertText', false, ${JSON.stringify(prompt)});
      return { inserted, text: ((el.tagName === 'TEXTAREA' ? el.value : el.textContent) || '') };
    })()`);
    typed = fallback.text;
    if (!fallback.inserted && !typed.includes(prompt)) {
      const active = await renderer.evaluate('document.activeElement?.getAttribute?.("data-slot") || document.activeElement?.tagName || ""');
      throw new Error(`The chat composer did not receive the prompt (active=${active}, typed=${JSON.stringify(typed)})`);
    }
  }
  await renderer.evaluate(`(() => {
    const el = window.__hermexComposerTarget;
    if (!el) return false;
    el.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'insertText', data: ${JSON.stringify(prompt)} }));
    return true;
  })()`);
  await pause(250);
  const enter = { key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13, nativeVirtualKeyCode: 13 };
  await renderer.call('Input.dispatchKeyEvent', { type: 'rawKeyDown', ...enter });
  await renderer.call('Input.dispatchKeyEvent', { type: 'keyUp', ...enter });
}

export function renderedText(renderer, selector, expected) {
  return renderer.evaluate(`Boolean(document.querySelector(${JSON.stringify(selector)})?.innerText.includes(${JSON.stringify(expected)}))`);
}

export function composerSendTargets(renderer, selector = '[data-slot="composer-rich-input"]') {
  return renderer.evaluate(`(() => {
    const editors = [...document.querySelectorAll(${JSON.stringify(selector)})]
      .filter(candidate => candidate.isContentEditable || candidate.tagName === 'TEXTAREA');
    const editor = editors.find(el => el.getClientRects().length) || editors[0];
    const scope = editor?.closest('[data-slot="composer-root"]') || editor?.closest('form') || document;
    const isSend = button => {
      if (button.disabled) return false;
      const label = (button.getAttribute('aria-label') || '').toLowerCase();
      return button.classList.contains('portal-composer-send') || label.includes('send');
    };
    let buttons = [...scope.querySelectorAll('button')].filter(button => button.getClientRects().length && isSend(button));
    if (!buttons.length) buttons = [...document.querySelectorAll('button')].filter(button => button.getClientRects().length && isSend(button));
    return buttons.map((button, index) => {
      const rect = button.getBoundingClientRect();
      return {
        index,
        x: Math.round(rect.left + rect.width / 2),
        y: Math.round(rect.top + rect.height / 2),
        aria: button.getAttribute('aria-label'),
        portal: button.classList.contains('portal-composer-send'),
        inRoot: scope !== document,
      };
    });
  })()`);
}
