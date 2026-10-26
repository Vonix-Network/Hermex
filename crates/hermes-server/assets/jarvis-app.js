/* VENIX Jarvis controller.
 *
 * The orb engine (orb-core.js) owns the canvas, the 20 variants, the state
 * machine and audio analysis. This file owns everything around it: the
 * conversation, the console panes, and the wiring to the Rust server.
 *
 * Two rules carried over from the orb work:
 *   1. Model output is data. It is rendered through a DOM builder, never
 *      innerHTML, so a reply containing markup cannot inject anything.
 *   2. A pane that cannot fetch says so in red. An empty box is a lie.
 */
(() => {
'use strict';

const $ = id => document.getElementById(id);
const orb = window.AgentOrb;

if (!orb) {
  console.error('[jarvis] AgentOrb missing — orb-core.js did not load');
  return;
}

/* ------------------------------------------------------------------ *
 * markdown → DOM (no innerHTML anywhere in the path)
 * ------------------------------------------------------------------ */
function el(tag, cls) {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  return n;
}

function inline(text, parent) {
  /* Handles `code`, **bold**, *em*, [link](url) in one pass. */
  let i = 0;
  while (i < text.length) {
    const rest = text.slice(i);

    const code = rest.match(/^`([^`]+)`/);
    if (code) { parent.appendChild(el('code')).textContent = code[1]; i += code[0].length; continue; }

    const bold = rest.match(/^\*\*([^*]+)\*\*/);
    if (bold) { parent.appendChild(el('strong')).textContent = bold[1]; i += bold[0].length; continue; }

    const em = rest.match(/^\*([^*]+)\*/);
    if (em) { parent.appendChild(el('em')).textContent = em[1]; i += em[0].length; continue; }

    const link = rest.match(/^\[([^\]]+)\]\(([^)\s]+)\)/);
    if (link) {
      /* Only http(s) becomes a live link. javascript:, data:, file: stay text. */
      if (/^https?:\/\//i.test(link[2])) {
        const a = el('a');
        a.textContent = link[1];
        a.href = link[2];
        a.target = '_blank';
        a.rel = 'noopener noreferrer';
        parent.appendChild(a);
      } else {
        parent.appendChild(document.createTextNode(link[0]));
      }
      i += link[0].length;
      continue;
    }

    /* plain run up to the next special character */
    const next = rest.slice(1).search(/[`*\[]/);
    const run = next === -1 ? rest : rest.slice(0, next + 1);
    parent.appendChild(document.createTextNode(run));
    i += run.length;
  }
}

function render(md) {
  const root = document.createDocumentFragment();
  const lines = String(md == null ? '' : md).replace(/\r\n/g, '\n').split('\n');
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];

    /* fenced code */
    const fence = line.match(/^```(\w*)/);
    if (fence) {
      const lang = fence[1] || '';
      const body = [];
      i++;
      while (i < lines.length && !/^```/.test(lines[i])) body.push(lines[i++]);
      i++;

      const wrap = el('div', 'vx-code');
      const head = el('div', 'vx-code-h');
      head.appendChild(document.createTextNode(lang || 'code'));
      const cp = el('button');
      cp.type = 'button';
      cp.textContent = 'copy';
      cp.addEventListener('click', () => {
        const t = body.join('\n');
        (navigator.clipboard ? navigator.clipboard.writeText(t) : Promise.reject())
          .then(() => { cp.textContent = 'copied'; setTimeout(() => cp.textContent = 'copy', 1400); },
                () => { cp.textContent = 'copy failed'; setTimeout(() => cp.textContent = 'copy', 1400); });
      });
      head.appendChild(cp);
      const pre = el('pre');
      pre.appendChild(el('code')).textContent = body.join('\n');
      wrap.appendChild(head);
      wrap.appendChild(pre);
      root.appendChild(wrap);
      continue;
    }

    /* headings */
    const h = line.match(/^(#{1,3})\s+(.*)$/);
    if (h) {
      const node = el('h' + h[1].length);
      inline(h[2], node);
      root.appendChild(node);
      i++;
      continue;
    }

    /* hr */
    if (/^\s*(---|\*\*\*)\s*$/.test(line)) { root.appendChild(el('hr')); i++; continue; }

    /* blockquote */
    if (/^>\s?/.test(line)) {
      const q = el('blockquote');
      const parts = [];
      while (i < lines.length && /^>\s?/.test(lines[i])) parts.push(lines[i++].replace(/^>\s?/, ''));
      inline(parts.join(' '), q);
      root.appendChild(q);
      continue;
    }

    /* ordered list */
    if (/^\s*\d+\.\s+/.test(line)) {
      const list = el('ol');
      while (i < lines.length && /^\s*\d+\.\s+/.test(lines[i])) {
        const li = el('li');
        inline(lines[i++].replace(/^\s*\d+\.\s+/, ''), li);
        list.appendChild(li);
      }
      root.appendChild(list);
      continue;
    }

    /* unordered list */
    if (/^\s*[-*]\s+/.test(line)) {
      const list = el('ul');
      while (i < lines.length && /^\s*[-*]\s+/.test(lines[i])) {
        const li = el('li');
        inline(lines[i++].replace(/^\s*[-*]\s+/, ''), li);
        list.appendChild(li);
      }
      root.appendChild(list);
      continue;
    }

    /* blank */
    if (!line.trim()) { i++; continue; }

    /* paragraph */
    const p = el('p');
    inline(line, p);
    root.appendChild(p);
    i++;
  }

  return root;
}

/* ------------------------------------------------------------------ *
 * conversation
 * ------------------------------------------------------------------ */
const msgs = $('msgs');
let sessionId = null;
let busy = false;
let spoke = false;

function stamp() {
  const d = new Date();
  return String(d.getHours()).padStart(2, '0') + ':' + String(d.getMinutes()).padStart(2, '0');
}

function bubble(role, text) {
  const b = el('div', 'b ' + (role === 'user' ? 'user' : 'agent'));
  b.appendChild(render(text));

  const meta = el('div', 'meta');
  meta.appendChild(document.createTextNode(stamp()));

  const cp = el('button');
  cp.type = 'button';
  cp.textContent = 'copy';
  cp.addEventListener('click', () => {
    (navigator.clipboard ? navigator.clipboard.writeText(String(text)) : Promise.reject())
      .then(() => { cp.textContent = 'copied'; setTimeout(() => cp.textContent = 'copy', 1400); },
            () => { cp.textContent = 'no clipboard'; setTimeout(() => cp.textContent = 'copy', 1400); });
  });
  meta.appendChild(cp);

  msgs.appendChild(b);
  msgs.appendChild(meta);
  msgs.scrollTop = msgs.scrollHeight;

  return {
    el: b,
    set(next) {
      b.textContent = '';
      b.appendChild(render(next));
      msgs.scrollTop = msgs.scrollHeight;
    }
  };
}

function setState(s) {
  $('status-text').textContent = s;
  orb.setState(s);
}

function fail(title, detail) {
  const b = bubble('agent', '**' + title + '**\n\n' + detail);
  b.el.classList.add('vx-err');
}

async function turn(text) {
  if (busy) return;
  busy = true;
  spoke = false;
  $('cs').disabled = true;

  setState('thinking');
  const live = bubble('agent', '…');

  try {
    const res = await fetch('/v1/chat', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      /* Contract matches orb-bridge.js: a flat `message` string plus an optional
       * `session_id`. Sending an OpenAI `messages` array is a 400. */
      body: JSON.stringify({
        message: text,
        session_id: sessionId
      })
    });

    if (!res.ok) {
      live.el.remove();
      fail('Turn failed', 'HTTP ' + res.status + ' from /v1/chat.');
      return;
    }

    const data = await res.json();
    if (data.session_id) sessionId = data.session_id;

    /* The server returns either a plain reply or an OpenAI-shaped message. */
    const reply = data.reply || data.final_text;

    if (typeof reply !== 'string' || !reply.trim()) {
      live.el.remove();
      fail('Empty reply', 'The server answered 200 but carried no message text.');
      return;
    }

    live.set(reply);
    setState('speaking');
    /* success: hold 'speaking' for the reply, then settle */
    spoke = true;
  } catch (e) {
    live.el.remove();
    fail('Turn failed', String(e && e.message ? e.message : e));
  } finally {
    busy = false;
    $('cs').disabled = false;
    /* `finally` runs as soon as `try` exits — success included. Resetting state
       here unconditionally would wipe the 'speaking' state in the same tick it
       was set, so the orb would never visibly speak. Only failure resets here;
       the success path settles on its own timer below. */
    if (!spoke) setState('idle');
  }

  if (spoke) setTimeout(() => setState('idle'), 900);
}

/* orb-core.js binds its own send() to #cs and #ci — it reads the input, appends
 * a plain `.b user` bubble and then calls AgentOrb.onSend. Fighting that binding
 * means two handlers racing on one input (the second sees an empty field and
 * silently does nothing). So we use the seam the orb documents:
 *   AgentOrb.onSend = text => { ... }
 * The orb owns the input; we own the turn. */

function upgradeUserBubble() {
  /* orb-core wrote the user text as plain textContent; give it the same
     markdown + meta treatment as every other bubble. */
  const all = msgs.querySelectorAll('.b.user');
  const last = all[all.length - 1];
  if (!last || last.dataset.upgraded) return;
  last.dataset.upgraded = '1';

  const raw = last.textContent;
  last.textContent = '';
  last.appendChild(render(raw));

  const meta = el('div', 'meta');
  meta.appendChild(document.createTextNode(stamp()));
  const cp = el('button');
  cp.type = 'button';
  cp.textContent = 'copy';
  cp.addEventListener('click', () => {
    (navigator.clipboard ? navigator.clipboard.writeText(raw) : Promise.reject())
      .then(() => { cp.textContent = 'copied'; setTimeout(() => cp.textContent = 'copy', 1400); },
            () => { cp.textContent = 'no clipboard'; setTimeout(() => cp.textContent = 'copy', 1400); });
  });
  meta.appendChild(cp);
  last.insertAdjacentElement('afterend', meta);
}

orb.onSend = text => {
  upgradeUserBubble();
  turn(String(text));
};

/* keep AgentOrb.say rendering through this module too, for anything else that
   calls it directly */
orb.say = (role, text) => {
  const h = bubble(role, text);
  return { el: h.el, set: h.set };
};

/* ------------------------------------------------------------------ *
 * console panes
 * ------------------------------------------------------------------ */
const consoleEl = $('console');

function openPane(name) {
  consoleEl.classList.add('open');
  document.querySelectorAll('.tab').forEach(t => t.classList.toggle('on', t.dataset.tab === name));
  document.querySelectorAll('.pane').forEach(p => p.classList.toggle('on', p.id === 'pane-' + name));
  document.querySelectorAll('.dockbtn').forEach(d => d.classList.toggle('on', d.dataset.open === name));
  load(name);
}

document.querySelectorAll('.dockbtn').forEach(b =>
  b.addEventListener('click', () => {
    if (consoleEl.classList.contains('open') && b.classList.contains('on')) {
      consoleEl.classList.remove('open');
      document.querySelectorAll('.dockbtn').forEach(d => d.classList.remove('on'));
    } else openPane(b.dataset.open);
  })
);

document.querySelectorAll('.tab').forEach(t =>
  t.addEventListener('click', () => openPane(t.dataset.tab))
);

async function getJSON(url) {
  const r = await fetch(url, { headers: { accept: 'application/json' } });
  if (!r.ok) throw new Error('HTTP ' + r.status);
  return r.json();
}

function row(label, desc, control) {
  const r = el('div', 'row');
  const l = el('div', 'lbl');
  l.appendChild(el('h3')).textContent = label;
  if (desc) l.appendChild(el('p')).textContent = desc;
  const c = el('div', 'ctl');
  if (typeof control === 'string') c.textContent = control;
  else if (control) c.appendChild(control);
  r.appendChild(l);
  r.appendChild(c);
  return r;
}

function paneError(host, what, e) {
  host.className = '';
  host.textContent = '';
  const d = el('div', 'empty bad');
  d.textContent = what + ' — ' + String(e && e.message ? e.message : e);
  host.appendChild(d);
}

let loaded = {};

async function load(name) {
  if (loaded[name]) return;
  loaded[name] = true;
  if (name === 'settings') return loadSettings();
  if (name === 'agents') return loadAgents();
  if (name === 'graph') return loadGraph();
}

/* ---- settings: everything read from the live server ---- */
async function loadSettings() {
  const host = $('settings-body');
  try {
    const [cfg, tools, models, sessions] = await Promise.all([
      getJSON('/api/config'),
      getJSON('/api/tools').catch(() => null),
      getJSON('/api/models').catch(() => null),
      getJSON('/api/sessions').catch(() => null)
    ]);

    host.className = '';
    host.textContent = '';

    /* orb picker — the 20 variants, live */
    const grid = el('div', 'orbgrid');
    const names = [
      'JARVIS golden core', 'Ultron crimson matrix', 'Arc reactor', 'Quantum swarm',
      'Holo gyroscope', 'Ferrofluid symbiote', 'Geodesic wireframe', 'Plasma nebula',
      'Synaptic lattice', 'Acoustic harmonics', 'DNA helix', 'Sonar radar',
      'Atomic orbitals', 'Hex shield dome', 'Iris eye', 'Singularity',
      'Radial spectrum', 'Crystal icosahedron', 'Harmonograph', 'Liquid core'
    ];
    let current = 4;
    try { current = +localStorage.getItem('venix_orb') || 4; } catch (e) { current = 4; }

    names.forEach((n, idx) => {
      const v = idx + 1;
      const b = el('button', 'obtn' + (v === current ? ' on' : ''));
      b.type = 'button';
      b.appendChild(document.createTextNode(String(v).padStart(2, '0') + ' ' + n.split(' ')[0]));
      const sub = el('i');
      sub.textContent = n.split(' ').slice(1).join(' ') || 'orb';
      b.appendChild(sub);
      b.addEventListener('click', () => {
        orb.setVariant(v);
        try { localStorage.setItem('venix_orb', String(v)); } catch (e) { /* private mode */ }
        grid.querySelectorAll('.obtn').forEach(x => x.classList.remove('on'));
        b.classList.add('on');
      });
      grid.appendChild(b);
    });

    host.appendChild(row('Orb', 'The visual for the agent. Applies immediately.', ''));
    host.appendChild(grid);

    host.appendChild(row('Model', 'Endpoint and credential the agent is running on',
      cfg.model || 'not set'));
    host.appendChild(row('Endpoint', 'OpenAI-compatible base URL',
      cfg.base_url || 'not set'));

    const keyRow = row('API key', 'Reported by name only — the value never leaves the server',
      (cfg.api_key_env || 'HERMES_API_KEY') + ' · ' + (cfg.api_key_present ? 'present' : 'MISSING'));
    if (!cfg.api_key_present) keyRow.querySelector('.ctl').classList.add('bad');
    else keyRow.querySelector('.ctl').classList.add('ok');
    host.appendChild(keyRow);

    host.appendChild(row('Auth mode', 'How requests are accepted', cfg.auth_mode || 'unknown'));
    host.appendChild(row('Max iterations', 'Turn ceiling per request', String(cfg.max_iterations ?? '—')));
    host.appendChild(row('Max tool calls', 'Tool ceiling per request', String(cfg.max_tool_calls ?? '—')));

    if (tools && Array.isArray(tools.tools)) {
      host.appendChild(row('Tools', tools.tools.length + ' registered',
        tools.tools.map(t => t.name || t).join(', ')));
    } else {
      const r = row('Tools', 'Could not read /api/tools', 'unavailable');
      r.querySelector('.ctl').classList.add('bad');
      host.appendChild(r);
    }

    if (models && Array.isArray(models.models)) {
      host.appendChild(row('Models', models.models.length + ' available', models.models.join(', ')));
    }

    if (sessions) {
      host.appendChild(row('Sessions', 'Live conversation slots',
        (sessions.active ?? sessions.count ?? '?') + ' of ' + (sessions.capacity ?? '?')));
    }
  } catch (e) {
    paneError(host, 'Settings could not load', e);
  }
}

/* ---- agents: this server has no fleet API yet, say so plainly ---- */
async function loadAgents() {
  const host = $('agents-body');
  const s = await getJSON('/api/sessions').catch(() => null);
  host.className = '';
  host.textContent = '';
  if (s) {
    host.appendChild(row('Active sessions', 'Each session is one conversation context',
      String(s.active ?? s.count ?? 0)));
    host.appendChild(row('Capacity', 'Configured ceiling', String(s.capacity ?? '—')));
  } else {
    const d = el('div', 'empty bad');
    d.textContent = '/api/sessions unavailable.';
    host.appendChild(d);
  }
  const d = el('div', 'empty');
  d.textContent = 'A sub-agent fleet needs a spawn API this server does not expose yet. '
    + 'Sessions above are real; nothing is invented here.';
  host.appendChild(d);
}

/* ---- graph: real index from /api/graph ---- */
async function loadGraph() {
  const host = $('graph-body');
  try {
    const g = await getJSON('/api/graph');
    host.className = '';
    host.textContent = '';

    host.appendChild(row('Root', 'Directory the server indexed', g.root || '—'));
    host.appendChild(row('Nodes', 'Directories + files',
      g.stats.nodes + '  (' + g.stats.dirs + ' dirs · ' + g.stats.files + ' files)'));
    host.appendChild(row('Edges', 'Parent → child containment', String(g.stats.edges)));

    if (g.truncated) {
      const warn = row('Truncated', 'The tree exceeded the index budget', 'yes — showing a prefix');
      warn.querySelector('.ctl').classList.add('bad');
      host.appendChild(warn);
    }

    const exts = {};
    g.nodes.forEach(n => { if (n.kind === 'file' && n.ext) exts[n.ext] = (exts[n.ext] || 0) + 1; });
    const top = Object.entries(exts).sort((a, b) => b[1] - a[1]).slice(0, 8);
    if (top.length) {
      host.appendChild(row('File types', 'Most common extensions', ''));
      const wrap = el('div', 'extlist');
      top.forEach(([ext, n]) => {
        const chip = el('span', 'extchip');
        chip.textContent = '.' + ext + ' ' + n;
        wrap.appendChild(chip);
      });
      host.appendChild(wrap);
    }

    const tree = el('div', 'tree');
    const MAX = 220;
    const byParent = new Map();
    g.nodes.forEach(n => {
      const k = n.parent == null ? -1 : n.parent;
      if (!byParent.has(k)) byParent.set(k, []);
      byParent.get(k).push(n);
    });
    let shown = 0;
    (function walk(parentId, depth) {
      if (shown >= MAX) return;
      const kids = (byParent.get(parentId) || []).sort((a, b) =>
        a.kind === b.kind ? a.label.localeCompare(b.label) : (a.kind === 'dir' ? -1 : 1));
      for (const n of kids) {
        if (shown >= MAX) return;
        shown++;
        const line = el('div', 'treeline');
        line.style.paddingLeft = (depth * 13) + 'px';
        const ic = el('span', 'ticon');
        ic.textContent = n.kind === 'dir' ? '▸' : '·';
        line.appendChild(ic);
        const nm = el('span', n.kind === 'dir' ? 'tdir' : 'tfile');
        nm.textContent = n.label;
        if (n.kind === 'file' && n.ext) nm.title = n.label + ' · .' + n.ext;
        line.appendChild(nm);
        tree.appendChild(line);
        if (n.kind === 'dir') walk(n.id, depth + 1);
      }
    })(0, 0);
    host.appendChild(row('Tree',
      shown < g.stats.nodes ? 'First ' + shown + ' of ' + g.stats.nodes : 'All nodes', ''));
    host.appendChild(tree);
  } catch (e) {
    paneError(host, 'Graph index unavailable', e);
  }
}

/* ------------------------------------------------------------------ *
 * voice controls (UI state only — no audio pipeline yet)
 * ------------------------------------------------------------------ */
const wake = { on: false };
$('wake-toggle').addEventListener('click', () => {
  wake.on = !wake.on;
  $('wake-toggle').textContent = wake.on ? 'Hey Jarvis: on' : 'Hey Jarvis: off';
  $('wake-toggle').classList.toggle('on', wake.on);
});

const follow = { on: true };
$('followup-toggle').addEventListener('click', () => {
  follow.on = !follow.on;
  $('followup-toggle').textContent = follow.on ? 'Follow-up 3s' : 'Follow-up: off';
  $('followup-toggle').classList.toggle('on', follow.on);
});

const engines = ['whisper', 'openai', 'elevenlabs'];
let engine = 0;
$('stt-toggle').addEventListener('click', () => {
  engine = (engine + 1) % engines.length;
  $('stt-toggle').textContent = 'STT: ' + engines[engine];
});

/* ------------------------------------------------------------------ *
 * boot
 * ------------------------------------------------------------------ */
$('btn-newchat').addEventListener('click', async () => {
  try {
    const r = await fetch('/api/session/new', { method: 'POST' });
    const d = await r.json();
    sessionId = d.session_id || null;
    msgs.textContent = '';
    greet();
  } catch (e) {
    fail('Could not start a session', String(e.message || e));
  }
});

function greet() {
  bubble('agent', 'Connected to Hermes. Ask me anything, or open a pane on the right.');
}

/* ------------------------------------------------------------------ *
 * take the demo bindings off the orb
 *
 * orb-core.js is the reference file, kept verbatim, and it ships demo controls:
 *   cv.onclick  → cycles idle/listening/thinking/speaking on every click
 *   q w e r     → jump straight to a state
 *   space       → speakDemo(), which fakes a "speaking" state with an oscillator
 *
 * In a real agent those states are not user-selectable — they are driven by the
 * turn lifecycle: listening while the mic is open, thinking while the request is
 * in flight, speaking while a reply is delivered, idle when it settles. Leaving
 * the demo bindings in place lets the UI display a state that is not true, which
 * is the same class of lie as an empty panel.
 *
 * So they are disabled here, from the app layer, without touching the reference.
 * Variant switching (1-0, arrows) and the real microphone (M) still work.
 * ------------------------------------------------------------------ */

/* clicking the orb focuses the composer instead of inventing a state */
const canvas = $('c');
canvas.onclick = () => { $('ci').focus(); };
canvas.style.cursor = 'text';

/* swallow the state keys and the fake-speech key before orb-core's window
   listener sees them. The composer already stops propagation for its own keys,
   so typing is unaffected. */
const DEMO_KEYS = new Set(['q', 'w', 'e', 'r', ' ']);
window.addEventListener('keydown', e => {
  const t = e.target;
  if (t && (t.id === 'ci' || t.tagName === 'INPUT' || t.tagName === 'TEXTAREA')) return;
  const k = e.key.length === 1 ? e.key.toLowerCase() : e.key;
  if (DEMO_KEYS.has(k) || e.code === 'Space') {
    e.stopImmediatePropagation();
    if (e.code === 'Space') e.preventDefault();
  }
}, true);

/* restore the saved orb before anything paints */
let saved = 4;
try { saved = +localStorage.getItem('venix_orb') || 4; } catch (e) { saved = 4; }
orb.setVariant(saved);
orb.setHudVisible(false);

/* orb-core.js ships a demo line — `say('agent','Type a message here. Press C to
   hide this chat.')` — and appends it to #msgs at parse time. Drop it, and drop
   the meta row this controller already attached to it. */
Array.prototype.forEach.call(msgs.querySelectorAll('.b.agent'), b => {
  if (/Type a message here\./.test(b.textContent)) {
    const next = b.nextElementSibling;
    if (next && next.classList.contains('meta')) next.remove();
    b.remove();
  }
});

/* orb-core rewrites document.title on every variant change; this is a full app,
   so put the product name back and keep it. */
const TITLE = 'VENIX Jarvis';
Object.defineProperty(document, 'title', {
  configurable: true,
  get: () => TITLE,
  set: () => { /* orb-core tries to rename the page; ignore */ }
});

greet();
setState('idle');
console.log('[jarvis] ready · orb', saved);
})();
