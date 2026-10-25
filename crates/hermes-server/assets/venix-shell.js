/* VENIX shell — our own controls, replacing the orb's testing hotbar.
 *
 * Three pieces:
 *
 *   1. A bottom dock of buttons (Harness / Status / Sweep / Settings / Console).
 *   2. Panels that open with a macOS-style window animation: scale up from the
 *      button that opened them, with a spring-ish ease and a dimmed backdrop.
 *      The origin is measured from the real button rect, so the window grows out
 *      of the thing you clicked rather than from the screen centre.
 *   3. A settings panel that actually changes the orb (variant picker) and the
 *      voice, instead of the orb's own test buttons.
 *
 * Rule held throughout: every panel shows data it actually fetched. A panel that
 * cannot fetch says so in red rather than rendering an empty box.
 */
(function () {
  'use strict';

  var orb = window.AgentOrb;
  if (!orb) return; /* the bridge already reported this */

  var $ = function (id) { return document.getElementById(id); };

  /* ---------------- styles ---------------- */
  var css = document.createElement('style');
  css.textContent = [
    /* dock */
    '.vx-dock{position:fixed;left:0;right:0;bottom:14px;z-index:30;display:flex;',
    'justify-content:center;gap:6px;padding:0 12px;pointer-events:none;flex-wrap:wrap}',
    '.vx-dock>*{pointer-events:auto}',
    '.vx-btn{font:12px ui-monospace,Menlo,Consolas,monospace;color:#cbd5e1;',
    'background:#080d16b8;backdrop-filter:blur(14px);-webkit-backdrop-filter:blur(14px);',
    'border:1px solid #ffffff1a;border-radius:999px;padding:8px 15px;cursor:pointer;',
    'transition:color .2s,border-color .2s,transform .12s,box-shadow .2s;',
    'box-shadow:0 10px 30px -8px #000c}',
    '.vx-btn:hover{color:#fff;border-color:#ffffff45;transform:translateY(-1px)}',
    '.vx-btn:active{transform:translateY(0) scale(.97)}',
    '.vx-btn:focus-visible{outline:2px solid var(--oc,#f59e0b);outline-offset:2px}',
    '.vx-btn .k{opacity:.45;font-size:10px;margin-left:6px}',

    /* backdrop */
    '.vx-scrim{position:fixed;inset:0;z-index:40;background:rgba(2,4,7,.55);',
    'backdrop-filter:blur(10px);-webkit-backdrop-filter:blur(10px);',
    'opacity:0;pointer-events:none;transition:opacity .28s ease}',
    '.vx-scrim.on{opacity:1;pointer-events:auto}',

    /* the window: macOS-like grow-from-button */
    '.vx-win{position:fixed;z-index:41;display:flex;flex-direction:column;',
    'background:#0a0f18f2;border:1px solid #ffffff20;border-radius:14px;',
    'box-shadow:0 40px 90px -20px #000f,0 0 40px -14px var(--oc,#f59e0b),',
    'inset 0 1px 0 #ffffff14;overflow:hidden;color:#e2e8f0;',
    'font:13px/1.5 ui-sans-serif,system-ui,sans-serif;',
    'transform-origin:var(--ox,50%) var(--oy,50%);',
    'pointer-events:none}',
    '.vx-win.on{pointer-events:auto}',
    '@media(prefers-reduced-motion:reduce){.vx-win,.vx-scrim{transition:opacity .15s}}',

    /* titlebar */
    '.vx-bar{display:flex;align-items:center;gap:9px;padding:11px 14px;',
    'border-bottom:1px solid #ffffff14;background:#ffffff06;flex:none}',
    '.vx-lights{display:flex;gap:7px;flex:none}',
    '.vx-light{width:11px;height:11px;border-radius:50%;border:none;padding:0;cursor:pointer;',
    'font:0/0 a;transition:filter .15s}',
    '.vx-light:hover{filter:brightness(1.35)}',
    '.vx-light.r{background:#ff5f57}.vx-light.y{background:#febc2e}.vx-light.g{background:#28c840}',
    '.vx-title{font-size:12px;color:#94a3b8;letter-spacing:.04em;flex:1;',
    'text-align:center;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}',
    '.vx-body{flex:1;min-height:0;overflow:auto;padding:14px}',
    '.vx-body::-webkit-scrollbar{width:8px}.vx-body::-webkit-scrollbar-thumb{',
    'background:#ffffff1f;border-radius:4px}',

    /* panel content */
    '.vx-row{display:flex;align-items:center;gap:10px;padding:9px 0;',
    'border-bottom:1px solid #ffffff0d}',
    '.vx-row:last-child{border-bottom:none}',
    '.vx-row .lbl{flex:1;color:#cbd5e1}',
    '.vx-row .val{color:#94a3b8;font:11px ui-monospace,monospace}',
    '.vx-pre{margin:0;font:11px/1.65 ui-monospace,Menlo,Consolas,monospace;',
    'color:#94a3b8;white-space:pre-wrap;word-break:break-word;user-select:text;-webkit-user-select:text}',
    '.vx-err{color:#ffb4ae;background:#2a0d0d;border:1px solid #f8514966;',
    'border-radius:8px;padding:10px 12px;font:11px ui-monospace,monospace}',
    '.vx-ok{color:#7ee787}',
    '.vx-grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(132px,1fr));gap:8px}',
    '.vx-orb{display:flex;flex-direction:column;gap:6px;align-items:stretch;',
    'background:#ffffff08;border:1px solid #ffffff14;border-radius:10px;padding:9px;',
    'cursor:pointer;transition:border-color .18s,transform .12s,background .18s;',
    'font:11px ui-sans-serif,system-ui,sans-serif;color:#cbd5e1;text-align:left}',
    '.vx-orb:hover{border-color:#ffffff3d;transform:translateY(-1px)}',
    '.vx-orb.on{border-color:var(--oc,#f59e0b);background:#ffffff12}',
    '.vx-orb .nm{white-space:nowrap;overflow:hidden;text-overflow:ellipsis}',
    '.vx-orb .sw{height:3px;border-radius:2px}',
    '.vx-sel,.vx-rng{font:inherit;color:#e2e8f0;background:#121821;',
    'border:1px solid #ffffff20;border-radius:8px;padding:6px 9px;max-width:200px}',
    '.vx-rng{padding:0;width:160px}',
    '.vx-toggle{appearance:none;width:38px;height:22px;border-radius:999px;',
    'background:#ffffff1f;position:relative;cursor:pointer;transition:background .2s;border:none}',
    '.vx-toggle::after{content:"";position:absolute;top:3px;left:3px;width:16px;height:16px;',
    'border-radius:50%;background:#fff;transition:left .2s}',
    '.vx-toggle:checked{background:var(--oc,#f59e0b)}',
    '.vx-toggle:checked::after{left:19px}'
  ].join('');
  document.head.appendChild(css);

  /* ---------------- dock ---------------- */
  var dock = document.createElement('div');
  dock.className = 'vx-dock';
  document.body.appendChild(dock);

  /* ---------------- window factory ---------------- */
  var scrim = document.createElement('div');
  scrim.className = 'vx-scrim';
  document.body.appendChild(scrim);

  var openWin = null;

  function close() {
    if (!openWin) return;
    var w = openWin;
    openWin = null;
    w.el.classList.remove('on');
    scrim.classList.remove('on');
    if (typeof w.el.animate === 'function') {
      w.el.animate(
        [{ transform: 'scale(1)', opacity: 1 }, { transform: 'scale(.92)', opacity: 0 }],
        { duration: 160, easing: 'ease-in', fill: 'both' }
      );
    }
    setTimeout(function () {
      if (w.el.parentNode) w.el.parentNode.removeChild(w.el);
    }, 180);
  }

  scrim.addEventListener('click', close);
  document.addEventListener('keydown', function (e) {
    if (e.key === 'Escape' && openWin) { e.stopPropagation(); close(); }
  }, true);

  function openPanel(opts) {
    close();

    var anchor = opts.anchor ? opts.anchor.getBoundingClientRect() : null;
    var vw = window.innerWidth, vh = window.innerHeight;
    var W = Math.min(opts.width || 560, vw - 32);
    var H = Math.min(opts.height || 460, vh - 120);

    /* Start small and centred on the button, then grow to the final box. The
       CSS transition animates left/top/width/height plus the scale, which is
       what gives the macOS "window grows out of the icon" feel. */
    var sx = anchor ? anchor.left + anchor.width / 2 : vw / 2;
    var sy = anchor ? anchor.top + anchor.height / 2 : vh / 2;

    var el = document.createElement('div');
    el.className = 'vx-win';
    el.setAttribute('role', 'dialog');
    el.setAttribute('aria-modal', 'true');
    el.setAttribute('aria-label', opts.title);

    var bar = document.createElement('div');
    bar.className = 'vx-bar';

    var lights = document.createElement('div');
    lights.className = 'vx-lights';
    [['r', 'Close'], ['y', 'Minimise'], ['g', 'Zoom']].forEach(function (pair) {
      var b = document.createElement('button');
      b.className = 'vx-light ' + pair[0];
      b.title = pair[1];
      b.textContent = '•';
      b.addEventListener('click', close);
      lights.appendChild(b);
    });

    var title = document.createElement('div');
    title.className = 'vx-title';
    title.textContent = opts.title;

    bar.appendChild(lights);
    bar.appendChild(title);
    bar.appendChild(document.createElement('div')).style.width = '44px';

    var body = document.createElement('div');
    body.className = 'vx-body';
    if (opts.render) opts.render(body);

    el.appendChild(bar);
    el.appendChild(body);
    document.body.appendChild(el);

    /* Final geometry, applied immediately. The motion is a Web Animations
       animation on top of it, not a CSS transition: a transition only advances
       when the compositor is ticking, so a backgrounded or headless tab leaves
       the window frozen at its start frame. WAAPI runs deterministically and,
       even if it never fires, the window is already correct. */
    var finalLeft = (vw - W) / 2;
    var finalTop = Math.max(20, (vh - H) / 2 - 20);
    el.style.left = finalLeft + 'px';
    el.style.top = finalTop + 'px';
    el.style.width = W + 'px';
    el.style.height = H + 'px';
    el.style.setProperty('--ox', '50%');
    el.style.setProperty('--oy', '50%');
    el.classList.add('on');
    scrim.classList.add('on');

    if (typeof el.animate === 'function') {
      /* Grow out of the button: the start box is a small rect centred on the
         anchor, and the first keyframe translates/scales from there. */
      var dx = sx - (finalLeft + W / 2);
      var dy = sy - (finalTop + H / 2);
      el.animate(
        [
          { transform: 'translate(' + dx + 'px,' + dy + 'px) scale(.12)', opacity: 0 },
          { transform: 'translate(' + (dx * 0.25) + 'px,' + (dy * 0.25) + 'px) scale(.97)', opacity: 1, offset: 0.72 },
          { transform: 'translate(0,0) scale(1)', opacity: 1 }
        ],
        { duration: 340, easing: 'cubic-bezier(.2,.9,.25,1.02)', fill: 'both' }
      );
    }

    openWin = { el: el, title: opts.title };
    return el;
  }

  /* ---------------- helpers ---------------- */
  function row(label, value) {
    var r = document.createElement('div');
    r.className = 'vx-row';
    var l = document.createElement('span');
    l.className = 'lbl';
    l.textContent = label;
    r.appendChild(l);
    if (value != null) {
      var v = document.createElement('span');
      v.className = 'val';
      v.textContent = value;
      r.appendChild(v);
    }
    return r;
  }

  function fail(box, where, err) {
    var d = document.createElement('div');
    d.className = 'vx-err';
    d.textContent = where + ' failed: ' + (err && err.message ? err.message : err);
    box.appendChild(d);
  }

  function getJSON(url) {
    return fetch(url, { headers: { accept: 'application/json' } }).then(function (r) {
      if (!r.ok) throw new Error('HTTP ' + r.status);
      return r.json();
    });
  }

  /* ---------------- panels ---------------- */

  function panelStatus(anchor) {
    openPanel({
      title: 'Runtime status', anchor: anchor, width: 540, height: 440,
      render: function (body) {
        body.innerHTML = '<p class="vx-pre">reading /status…</p>';
        getJSON('/status').then(function (s) {
          body.innerHTML = '';
          Object.keys(s).forEach(function (k) {
            body.appendChild(row(k.replace(/_/g, ' '), String(s[k])));
          });
          var pre = document.createElement('pre');
          pre.className = 'vx-pre';
          pre.style.marginTop = '12px';
          pre.textContent = JSON.stringify(s, null, 2);
          body.appendChild(pre);
        }).catch(function (e) { body.innerHTML = ''; fail(body, 'Reading /status', e); });
      }
    });
  }

  function panelHarness(anchor) {
    openPanel({
      title: 'Harness surface', anchor: anchor, width: 600, height: 470,
      render: function (body) {
        body.innerHTML = '<p class="vx-pre">reading /api/harness…</p>';
        getJSON('/api/harness').then(function (h) {
          body.innerHTML = '';
          body.appendChild(row('surface', h.surface));
          body.appendChild(row('always-on cap', h.always_on_max + ' chars'));
          body.appendChild(row('skills', h.skill_dir + '/'));
          body.appendChild(row('subagents', h.subagent_dir + '/'));
          body.appendChild(row('scripts', h.script_dir + '/'));
          body.appendChild(row('plugins', (h.plugin_dir || '(unsupported)') + '/'));
          var t = document.createElement('div');
          t.className = 'vx-row';
          t.innerHTML = '<span class="lbl">always-on files</span>';
          body.appendChild(t);
          var pre = document.createElement('pre');
          pre.className = 'vx-pre';
          pre.textContent = (h.always_on || []).map(function (p) { return '  ' + p; }).join('\n');
          body.appendChild(pre);
        }).catch(function (e) { body.innerHTML = ''; fail(body, 'Reading /api/harness', e); });
      }
    });
  }

  function panelSettings(anchor) {
    openPanel({
      title: 'Settings', anchor: anchor, width: 620, height: 520,
      render: function (body) {
        /* --- orb picker --- */
        var h = document.createElement('div');
        h.className = 'vx-row';
        h.innerHTML = '<span class="lbl">Orb</span>';
        body.appendChild(h);

        var grid = document.createElement('div');
        grid.className = 'vx-grid';
        var NAMES = ['JARVIS golden core', 'Ultron crimson matrix', 'Arc reactor', 'Quantum swarm',
          'Holo gyroscope', 'Ferrofluid symbiote', 'Geodesic wireframe', 'Plasma nebula',
          'Synaptic lattice', 'Acoustic harmonics', 'DNA helix', 'Sonar radar',
          'Atomic orbitals', 'Hex shield dome', 'Iris eye', 'Singularity',
          'Radial spectrum', 'Crystal icosahedron', 'Harmonograph', 'Liquid core'];
        var SWATCH = [['#f59e0b', '#22d3ee', '#a78bfa', '#fde047'], ['#991b1b', '#fb923c', '#fecaca', '#ef4444'],
          ['#38bdf8', '#34d399', '#c084fc', '#e0f2fe'], ['#10b981', '#60a5fa', '#f472b6', '#fbbf24']];

        function current() {
          try { return orb.getStatus().variant; } catch (e) { return 4; }
        }

        NAMES.forEach(function (name, i) {
          var b = document.createElement('button');
          b.className = 'vx-orb' + (current() === i + 1 ? ' on' : '');
          b.type = 'button';
          var nm = document.createElement('span');
          nm.className = 'nm';
          nm.textContent = (i + 1) + '. ' + name;
          var sw = document.createElement('span');
          sw.className = 'sw';
          var pal = SWATCH[i % SWATCH.length];
          sw.style.background = 'linear-gradient(90deg,' + pal.join(',') + ')';
          b.appendChild(nm);
          b.appendChild(sw);
          b.addEventListener('click', function () {
            orb.setVariant(i + 1);
            grid.querySelectorAll('.vx-orb').forEach(function (x) { x.classList.remove('on'); });
            b.classList.add('on');
          });
          grid.appendChild(b);
        });
        body.appendChild(grid);

        /* --- voice --- */
        var vh = document.createElement('div');
        vh.className = 'vx-row';
        vh.style.marginTop = '14px';
        vh.innerHTML = '<span class="lbl">Voice</span>';
        body.appendChild(vh);

        var sel = document.createElement('select');
        sel.className = 'vx-sel';
        var voices = window.speechSynthesis ? window.speechSynthesis.getVoices() : [];
        voices.forEach(function (v) {
          var o = document.createElement('option');
          o.value = v.name;
          o.textContent = v.name + ' — ' + v.lang;
          sel.appendChild(o);
        });
        if (!voices.length) {
          var o = document.createElement('option');
          o.textContent = '(no voices reported yet)';
          sel.appendChild(o);
        }
        var vr = row('Spoken replies', null);
        vr.appendChild(sel);
        body.appendChild(vr);

        var speakRow = row('Speak replies', null);
        var spk = document.createElement('input');
        spk.type = 'checkbox';
        spk.className = 'vx-toggle';
        spk.checked = true;
        spk.addEventListener('change', function () {
          window.VenixOrb.speakEnabled = spk.checked;
        });
        speakRow.appendChild(spk);
        body.appendChild(speakRow);

        /* --- rate / pitch --- */
        [['Rate', 'rate', 0.7, 1.4, 1], ['Pitch', 'pitch', 0.6, 1.3, 1]].forEach(function (spec) {
          var r = row(spec[0], null);
          var inp = document.createElement('input');
          inp.type = 'range';
          inp.className = 'vx-rng';
          inp.min = spec[2]; inp.max = spec[3]; inp.step = 0.02; inp.value = spec[4];
          inp.addEventListener('input', function () { window.VenixOrb[spec[1]] = parseFloat(inp.value); });
          r.appendChild(inp);
          body.appendChild(r);
        });

        /* --- mic + hud --- */
        var micRow = row('Microphone', null);
        var micBtn = document.createElement('button');
        micBtn.className = 'vx-btn';
        micBtn.textContent = 'Toggle mic';
        micBtn.addEventListener('click', function () { orb.toggleMicrophone(); });
        micRow.appendChild(micBtn);
        body.appendChild(micRow);

        var hudRow = row('Interface', null);
        var pureBtn = document.createElement('button');
        pureBtn.className = 'vx-btn';
        pureBtn.textContent = 'Pure orb';
        pureBtn.addEventListener('click', function () {
          orb.setHudVisible(false);
          close();
        });
        hudRow.appendChild(pureBtn);
        body.appendChild(hudRow);

        if (window.speechSynthesis) {
          window.speechSynthesis.onvoiceschanged = function () {
            var vs = window.speechSynthesis.getVoices();
            if (!vs.length) return;
            sel.innerHTML = '';
            vs.forEach(function (v) {
              var o = document.createElement('option');
              o.value = v.name;
              o.textContent = v.name + ' — ' + v.lang;
              sel.appendChild(o);
            });
          };
        }
      }
    });
  }

  function panelSweep(anchor) {
    openPanel({
      title: 'Benchmark sweeps', anchor: anchor, width: 580, height: 400,
      render: function (body) {
        var p = document.createElement('p');
        p.className = 'vx-pre';
        p.textContent =
          'The sweep engine is implemented (adapter → substrate → judge → report) but it ' +
          'needs a materialised benchmark dataset on disk. It is not vendored with the binary.\n\n' +
          'Run one from a shell:\n\n' +
          '  hermes harness sweep \\\n' +
          '    --dataset <path/to/job-bench/dataset/main> \\\n' +
          '    --split all \\\n' +
          '    --run-root <path/for/runs>\n\n' +
          'The summary prints a `failed` count alongside `merged`. Read both — a sweep that ' +
          'looks clean because tasks were dropped is the failure this report exists to catch.';
        body.appendChild(p);
      }
    });
  }

  function panelConsole(anchor) {
    openPanel({
      title: 'Console', anchor: anchor, width: 520, height: 400,
      render: function (body) {
        var p = document.createElement('p');
        p.className = 'vx-pre';
        p.textContent =
          'The full console (chat + status + harness + settings panes) is at /.\n\n' +
          'This orb is the primary surface; the console is the operator view.\n\n' +
          'Keyboard, on the orb:\n' +
          '  1-0 / Shift+1-0   orbs 1-20\n' +
          '  ← →               cycle orbs\n' +
          '  Q W E R           idle / listening / thinking / speaking\n' +
          '  M                 microphone\n' +
          '  C                 show or hide chat\n' +
          '  /                 focus the message box\n' +
          '  H                 pure orb (hides the HUD)\n' +
          '  Esc               close this window';
        body.appendChild(p);
        var b = document.createElement('button');
        b.className = 'vx-btn';
        b.textContent = 'Open the console';
        b.style.marginTop = '12px';
        b.addEventListener('click', function () { window.location.href = '/'; });
        body.appendChild(b);
      }
    });
  }

  /* ---------------- dock buttons ---------------- */
  var BUTTONS = [
    { label: 'Harness', fn: panelHarness },
    { label: 'Status', fn: panelStatus },
    { label: 'Sweep', fn: panelSweep },
    { label: 'Settings', fn: panelSettings },
    { label: 'Console', fn: panelConsole }
  ];

  BUTTONS.forEach(function (spec) {
    var b = document.createElement('button');
    b.className = 'vx-btn';
    b.type = 'button';
    b.textContent = spec.label;
    b.addEventListener('click', function () { spec.fn(b); });
    dock.appendChild(b);
  });

  /* ---------------- expose ---------------- */
  window.VenixShell = {
    open: openPanel,
    close: close,
    panels: {
      status: panelStatus, harness: panelHarness,
      settings: panelSettings, sweep: panelSweep, console: panelConsole
    }
  };
})();
