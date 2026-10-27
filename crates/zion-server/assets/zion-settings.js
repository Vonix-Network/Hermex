/* Zion settings — the full Zion settings surface, in the orb UI.
 *
 * Replaces the placeholder settings panel with real sections, each backed by a
 * live endpoint:
 *
 *   Appearance  → orb picker (20), drives AgentOrb.setVariant
 *   Voice       → system voices, rate, pitch, speak toggle, mic
 *   Model       → current model, provider, base URL, key PRESENCE (never value)
 *   Tools       → the tools this build registered, from /api/tools
 *   Sessions    → live sessions with message counts, new/clear
 *   Harness     → the editable surface and its cap, from /api/harness
 *   Runtime     → auth mode, bind, limits, from /api/config
 *
 * Rule: every value shown came from a fetch. A section that cannot fetch renders
 * its error in red. Nothing is defaulted to look healthy.
 */
(function () {
  'use strict';

  var orb = window.AgentOrb;
  if (!orb) return;

  /* ---------------- small builders ---------------- */
  function el(tag, cls, text) {
    var n = document.createElement(tag);
    if (cls) n.className = cls;
    if (text != null) n.textContent = text;
    return n;
  }

  function row(label, value) {
    var r = el('div', 'vx-row');
    r.appendChild(el('span', 'lbl', label));
    if (value != null) r.appendChild(el('span', 'val', String(value)));
    return r;
  }

  function section(title) {
    var s = el('div', 'vx-sec');
    s.appendChild(el('div', 'vx-sec-t', title));
    return s;
  }

  function err(box, what, e) {
    var d = el('div', 'vx-err', what + ' — ' + (e && e.message ? e.message : e));
    box.appendChild(d);
  }

  function get(url) {
    return fetch(url, { headers: { accept: 'application/json' } }).then(function (r) {
      if (!r.ok) throw new Error('HTTP ' + r.status);
      return r.json();
    });
  }

  function post(url, body) {
    return fetch(url, {
      method: 'POST',
      headers: { 'content-type': 'application/json', accept: 'application/json' },
      body: JSON.stringify(body || {})
    }).then(function (r) {
      return r.text().then(function (t) {
        if (!r.ok) throw new Error('HTTP ' + r.status + ' — ' + t);
        try { return JSON.parse(t); } catch (e) { return {}; }
      });
    });
  }

  /* ---------------- shared state the panels read ---------------- */
  var S = window.ZionSettings = {
    voice: null, rate: 1, pitch: 1, speak: true, sessionId: null
  };

  /* ---------------- Appearance ---------------- */
  var ORBS = [
    ['ZION golden core', ['#f59e0b', '#22d3ee', '#a78bfa', '#fde047']],
    ['Ultron crimson matrix', ['#991b1b', '#fb923c', '#fecaca', '#ef4444']],
    ['Arc reactor', ['#38bdf8', '#34d399', '#c084fc', '#e0f2fe']],
    ['Quantum swarm', ['#10b981', '#60a5fa', '#f472b6', '#fbbf24']],
    ['Holo gyroscope', ['#a855f7', '#22d3ee', '#f43f5e', '#e879f9']],
    ['Ferrofluid symbiote', ['#e2e8f0', '#7dd3fc', '#c4b5fd', '#fda4af']],
    ['Geodesic wireframe', ['#06b6d4', '#4ade80', '#e879f9', '#fde68a']],
    ['Plasma nebula', ['#ec4899', '#38bdf8', '#a3e635', '#fb923c']],
    ['Synaptic lattice', ['#eab308', '#2dd4bf', '#818cf8', '#fb7185']],
    ['Acoustic harmonics', ['#cbd5e1', '#38bdf8', '#c084fc', '#ffffff']],
    ['DNA helix', ['#34d399', '#60a5fa', '#f59e0b', '#f472b6']],
    ['Sonar radar', ['#22c55e', '#06b6d4', '#ef4444', '#facc15']],
    ['Atomic orbitals', ['#60a5fa', '#2dd4bf', '#f97316', '#e879f9']],
    ['Hex shield dome', ['#38bdf8', '#4ade80', '#fbbf24', '#f87171']],
    ['Iris eye', ['#38bdf8', '#fbbf24', '#a78bfa', '#f87171']],
    ['Singularity', ['#f97316', '#818cf8', '#e11d48', '#fde047']],
    ['Radial spectrum', ['#67e8f9', '#a3e635', '#c084fc', '#fb7185']],
    ['Crystal icosahedron', ['#a5f3fc', '#86efac', '#f0abfc', '#fde68a']],
    ['Harmonograph', ['#f0abfc', '#5eead4', '#fcd34d', '#fda4af']],
    ['Liquid core', ['#3b82f6', '#14b8a6', '#8b5cf6', '#f472b6']]
  ];

  function secAppearance(body) {
    var s = section('Appearance');
    var grid = el('div', 'vx-grid');
    var cur = 4;
    try { cur = orb.getStatus().variant; } catch (e) { /* keep default */ }

    ORBS.forEach(function (spec, i) {
      var b = el('button', 'vx-orb' + (cur === i + 1 ? ' on' : ''));
      b.type = 'button';
      b.appendChild(el('span', 'nm', (i + 1) + '. ' + spec[0]));
      var sw = el('span', 'sw');
      sw.style.background = 'linear-gradient(90deg,' + spec[1].join(',') + ')';
      b.appendChild(sw);
      b.addEventListener('click', function () {
        orb.setVariant(i + 1);
        grid.querySelectorAll('.vx-orb').forEach(function (x) { x.classList.remove('on'); });
        b.classList.add('on');
      });
      grid.appendChild(b);
    });
    s.appendChild(grid);

    var hud = row('Interface', null);
    var pure = el('button', 'vx-btn', 'Pure orb');
    pure.addEventListener('click', function () { orb.setHudVisible(false); window.ZionShell.close(); });
    hud.appendChild(pure);
    s.appendChild(hud);
    body.appendChild(s);
  }

  /* ---------------- Voice ---------------- */
  function secVoice(body) {
    var s = section('Voice');

    var vr = row('Spoken replies', null);
    var sel = el('select', 'vx-sel');
    function fillVoices() {
      var voices = window.speechSynthesis ? window.speechSynthesis.getVoices() : [];
      sel.replaceChildren();
      if (!voices.length) {
        sel.appendChild(el('option', null, '(no voices reported)'));
        return;
      }
      voices.forEach(function (v) {
        var o = el('option', null, v.name + ' — ' + v.lang);
        o.value = v.name;
        sel.appendChild(o);
      });
      if (S.voice) sel.value = S.voice;
    }
    fillVoices();
    if (window.speechSynthesis) window.speechSynthesis.onvoiceschanged = fillVoices;
    sel.addEventListener('change', function () { S.voice = sel.value; });
    vr.appendChild(sel);
    s.appendChild(vr);

    [['Rate', 'rate', 0.7, 1.4, 1], ['Pitch', 'pitch', 0.6, 1.3, 1]].forEach(function (spec) {
      var r = row(spec[0], null);
      var inp = el('input', 'vx-rng');
      inp.type = 'range';
      inp.min = spec[2]; inp.max = spec[3]; inp.step = 0.02; inp.value = spec[4];
      var out = el('span', 'val', spec[4].toFixed(2));
      inp.addEventListener('input', function () {
        S[spec[1]] = parseFloat(inp.value);
        out.textContent = parseFloat(inp.value).toFixed(2);
      });
      r.appendChild(inp);
      r.appendChild(out);
      s.appendChild(r);
    });

    var spk = row('Speak replies aloud', null);
    var tg = el('input', 'vx-toggle');
    tg.type = 'checkbox';
    tg.checked = true;
    tg.addEventListener('change', function () { S.speak = tg.checked; });
    spk.appendChild(tg);
    s.appendChild(spk);

    var mic = row('Microphone', null);
    var mb = el('button', 'vx-btn', 'Toggle');
    mb.addEventListener('click', function () { orb.toggleMicrophone(); });
    mic.appendChild(mb);
    s.appendChild(mic);

    var test = row('Test the voice', null);
    var tb = el('button', 'vx-btn', 'Speak sample');
    tb.addEventListener('click', function () { orb.speakDemo(); });
    test.appendChild(tb);
    s.appendChild(test);

    body.appendChild(s);
  }

  /* ---------------- Model ---------------- */
  function secModel(body) {
    var s = section('Model');
    body.appendChild(s);
    get('/api/config').then(function (c) {
      s.appendChild(row('Model', c.model));
      s.appendChild(row('Provider', c.base_url));
      s.appendChild(row('Key variable', c.api_key_env));
      var kr = row('Key present', null);
      kr.appendChild(el('span', 'val ' + (c.api_key_present ? 'vx-ok' : 'vx-bad'),
        c.api_key_present ? 'yes' : 'NO — chat will fail'));
      s.appendChild(kr);
    }).catch(function (e) { err(s, 'Reading /api/config', e); });

    get('/api/models').then(function (m) {
      s.appendChild(row('Available', (m.available || []).join(', ')));
      var n = el('div', 'vx-note', m.note);
      s.appendChild(n);
    }).catch(function (e) { err(s, 'Reading /api/models', e); });
  }

  /* ---------------- Tools ---------------- */
  function secTools(body) {
    var s = section('Tools');
    body.appendChild(s);
    s.appendChild(el('div', 'vx-pre', 'reading…'));
    get('/api/tools').then(function (t) {
      s.replaceChildren();
      s.appendChild(el('div', 'vx-sec-t', 'Tools — ' + t.count + ' registered'));
      (t.tools || []).forEach(function (tool) {
        var r = row(tool.name, null);
        var d = el('span', 'val');
        d.style.maxWidth = '55%';
        d.style.textAlign = 'right';
        d.textContent = tool.description;
        r.appendChild(d);
        s.appendChild(r);
      });
      if (!t.count) s.appendChild(el('div', 'vx-note', 'No tools registered in this build.'));
    }).catch(function (e) { s.replaceChildren(); s.appendChild(el('div', 'vx-sec-t', 'Tools')); err(s, 'Reading /api/tools', e); });
  }

  /* ---------------- Sessions ---------------- */
  function secSessions(body) {
    var s = section('Sessions');
    body.appendChild(s);
    var list = el('div');
    s.appendChild(list);

    function refresh() {
      list.replaceChildren();
      list.appendChild(el('div', 'vx-pre', 'reading…'));
      get('/api/sessions').then(function (d) {
        list.replaceChildren();
        list.appendChild(row('Live', d.count + ' of ' + d.max));
        if (!d.count) {
          list.appendChild(el('div', 'vx-note', 'No sessions yet — send a message to create one.'));
          return;
        }
        (d.sessions || []).forEach(function (sess) {
          var r = row(sess.id.slice(0, 18) + '…', sess.messages + ' msgs');
          var b = el('button', 'vx-btn', 'Clear');
          b.style.marginLeft = '8px';
          b.addEventListener('click', function () {
            post('/api/session/clear', { session_id: sess.id })
              .then(refresh)
              .catch(function (e) { err(list, 'Clearing', e); });
          });
          r.appendChild(b);
          list.appendChild(r);
        });
      }).catch(function (e) { list.replaceChildren(); err(list, 'Reading /api/sessions', e); });
    }

    var actions = row('Actions', null);
    var nb = el('button', 'vx-btn', 'New session');
    nb.addEventListener('click', function () {
      post('/api/session/new', {}).then(function (d) {
        S.sessionId = d.session_id;
        if (window.ZionOrb) window.ZionOrb.session(d.session_id);
        refresh();
      }).catch(function (e) { err(list, 'New session', e); });
    });
    actions.appendChild(nb);
    var rb = el('button', 'vx-btn', 'Refresh');
    rb.style.marginLeft = '6px';
    rb.addEventListener('click', refresh);
    actions.appendChild(rb);
    s.appendChild(actions);

    refresh();
  }

  /* ---------------- Harness ---------------- */
  function secHarness(body) {
    var s = section('Harness');
    body.appendChild(s);
    get('/api/harness').then(function (h) {
      s.appendChild(row('Surface', h.surface));
      s.appendChild(row('Always-on cap', h.always_on_max + ' chars'));
      s.appendChild(row('Skills', h.skill_dir + '/'));
      s.appendChild(row('Subagents', h.subagent_dir + '/'));
      s.appendChild(row('Scripts', h.script_dir + '/'));
      s.appendChild(row('Plugins', (h.plugin_dir || '(none)') + '/'));
      var pre = el('pre', 'vx-pre');
      pre.style.marginTop = '8px';
      pre.textContent = (h.always_on || []).map(function (p) { return '  ' + p; }).join('\n');
      s.appendChild(pre);
    }).catch(function (e) { err(s, 'Reading /api/harness', e); });
  }

  /* ---------------- Runtime ---------------- */
  function secRuntime(body) {
    var s = section('Runtime');
    body.appendChild(s);
    get('/api/config').then(function (c) {
      s.appendChild(row('Auth mode', c.auth_mode));
      s.appendChild(row('Bind', c.bind));
      s.appendChild(row('Workspace', c.workspace));
      s.appendChild(row('Max iterations', c.max_iterations));
      s.appendChild(row('Max tool calls', c.max_tool_calls));
    }).catch(function (e) { err(s, 'Reading /api/config', e); });

    get('/status').then(function (st) {
      s.appendChild(row('Service', st.service + ' ' + st.version));
      s.appendChild(row('Provider route', st.provider_route));
      s.appendChild(row('Gateway', st.gateway_enabled ? 'enabled' : 'disabled'));
      s.appendChild(row('Cron', st.cron_enabled ? 'enabled' : 'disabled'));
    }).catch(function (e) { err(s, 'Reading /status', e); });
  }

  /* ---------------- register ---------------- */
  window.ZionSettings.sections = [
    { id: 'appearance', title: 'Appearance', render: secAppearance },
    { id: 'voice', title: 'Voice', render: secVoice },
    { id: 'model', title: 'Model', render: secModel },
    { id: 'tools', title: 'Tools', render: secTools },
    { id: 'sessions', title: 'Sessions', render: secSessions },
    { id: 'harness', title: 'Harness', render: secHarness },
    { id: 'runtime', title: 'Runtime', render: secRuntime }
  ];
})();
