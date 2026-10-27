/* Zion chat — the orb's conversation surface, upgraded in place.
 *
 * Two sources, deliberately kept separate:
 *
 *   LOOK   stays the orb's own. `AgentOrb.say` already emits `.b.user` /
 *          `.b.agent` bubbles with glass, blur, an --oc accent border and its
 *          `up` entrance animation. That is the aesthetic being kept, so this
 *          module keeps emitting exactly those classes.
 *
 *   CONTENT  is ported from cindy.app, read from its real source rather than
 *          screenshots — packages/design-tokens and components/chat:
 *            markdown → DOM (headings, lists, quotes, links, inline code)
 *            fenced code blocks with a language label and copy
 *            collapsible tool-call cards
 *            per-message meta row (time · copy · speak)
 *            streaming caret, jump-to-bottom chip
 *            a composer that grows, Enter sends, Shift+Enter newlines
 *          The dark palette values kept for the new elements:
 *            surface-elevated #2c2c2a  border-default #3c3c3a
 *            text-primary #d4d4d4      text-secondary #a3a3a3
 *            text-tertiary #737373     msg-link #60a5fa
 *            diff-add #7ee787          diff-del #ff7b72
 *
 * Model text is data: it is rendered through a DOM builder, never innerHTML,
 * so a reply containing markup cannot inject anything.
 */
(function () {
  'use strict';

  var orb = window.AgentOrb;
  if (!orb) return;

  var T = {
    surface: '#1f1f1e',
    elevated: '#2c2c2a',
    border: '#3c3c3a',
    chip: '#3c3c3a',
    text: '#d4d4d4',
    text2: '#a3a3a3',
    text3: '#737373',
    link: '#60a5fa',
    add: '#7ee787',
    del: '#ff7b72',
    ring: '#417cdd'
  };

  /* ---------------- stylesheet ----------------
   Scoped to what the orb does not already style. The bubble itself is left
   alone on purpose: `.b` already has glass, blur, the --oc accent and the
   `up` entrance. Adding a second bubble style would fight it.
   ------------------------------------------------------------------ */
  var CSS = [
    /* richer bubbles need room than the orb's 82% default */
    '.b{max-width:min(86%,620px)}',

    /* ---- content typography (the console type scale, orb's colours) ---- */
    '.b p{margin:0 0 8px}.b p:last-child{margin-bottom:0}',
    '.b strong{color:#fff;font-weight:600}',
    '.b em{font-style:italic;opacity:.94}',
    '.b a{color:' + T.link + ';text-decoration:none;border-bottom:1px solid transparent}',
    '.b a:hover{border-bottom-color:' + T.link + '}',
    '.b ul,.b ol{margin:6px 0;padding-left:20px}',
    '.b li{margin:3px 0}',
    '.b h1,.b h2,.b h3{margin:10px 0 6px;color:#fff;font-weight:600;line-height:1.35}',
    '.b h1{font-size:17px}.b h2{font-size:15px}.b h3{font-size:14px}',
    '.b h1:first-child,.b h2:first-child,.b h3:first-child{margin-top:0}',
    '.b blockquote{margin:8px 0;padding:2px 0 2px 11px;',
    'border-left:3px solid #404040;color:' + T.text + '}',
    '.b hr{border:none;border-top:1px solid #ffffff1f;margin:12px 0}',

    /* inline code — msg-code-inline-bg (surface-chip) */
    '.b code{background:' + T.chip + ';color:#e6edf3;border-radius:4px;',
    'padding:1.5px 5px;font:12.5px ui-monospace,Menlo,Consolas,monospace}',

    /* fenced code — msg-code-block-bg + border */
    '.vx-code{margin:9px 0;border:1px solid ' + T.border + ';border-radius:10px;',
    'background:#0a0d14e6;overflow:hidden;backdrop-filter:blur(8px)}',
    '.vx-code-h{display:flex;align-items:center;justify-content:space-between;',
    'padding:6px 10px;background:#ffffff08;border-bottom:1px solid ' + T.border + ';',
    'font:10px ui-monospace,monospace;color:' + T.text3 + ';text-transform:uppercase;',
    'letter-spacing:.08em}',
    '.vx-code-h button{background:none;border:none;color:' + T.text3 + ';cursor:pointer;',
    'font:10px ui-monospace,monospace;padding:2px 6px;border-radius:4px;transition:.15s}',
    '.vx-code-h button:hover{background:#ffffff17;color:' + T.text + '}',
    '.vx-code pre{margin:0;padding:10px 12px;overflow-x:auto;',
    'font:12.5px/1.55 ui-monospace,Menlo,Consolas,monospace;color:#e6edf3;',
    'scrollbar-width:thin}',
    '.vx-code pre code{background:none;padding:0;font-size:inherit}',

    /* tool call card — msg-tool-card-* */
    '.vx-tool{margin:7px 0;border:1px solid ' + T.border + ';border-radius:9px;',
    'background:#ffffff08;overflow:hidden;font-size:12px}',
    '.vx-tool-h{display:flex;align-items:center;gap:7px;padding:7px 10px;cursor:pointer;',
    'color:' + T.text + ';user-select:none}',
    '.vx-tool-h:hover{background:#ffffff0a}',
    '.vx-tool-h .chev{color:' + T.text2 + ';transition:transform .18s;font-size:9px}',
    '.vx-tool.open .chev{transform:rotate(90deg)}',
    '.vx-tool-h .nm{font-family:ui-monospace,monospace;font-weight:600}',
    '.vx-tool-h .st{margin-left:auto;font-size:10px;color:' + T.text3 + '}',
    '.vx-tool-b{display:none;padding:0 10px 9px;color:' + T.text2 + ';',
    'font:11.5px ui-monospace,monospace;white-space:pre-wrap;overflow-wrap:anywhere}',
    '.vx-tool.open .vx-tool-b{display:block}',
    '.vx-tool.ok .st{color:#2aae5b}.vx-tool.bad .st{color:#f85149}',

    /* meta row under a bubble */
    '.vx-meta{display:flex;align-items:center;gap:7px;margin:4px 2px 0;',
    'font:10px ui-monospace,monospace;color:' + T.text3 + ';letter-spacing:.02em;',
    'opacity:0;transition:opacity .18s}',
    '.b:hover + .vx-meta,.vx-meta:hover,.vx-meta.pin{opacity:1}',
    '.vx-meta .sep{opacity:.4}',
    '.vx-act{background:none;border:none;color:' + T.text3 + ';cursor:pointer;',
    'padding:2px 5px;border-radius:5px;font:10px ui-monospace,monospace;transition:.15s}',
    '.vx-act:hover{background:#ffffff14;color:' + T.text + '}',

    /* streaming caret */
    '.vx-caret{display:inline-block;width:6px;height:13px;margin-left:2px;',
    'background:' + T.text + ';vertical-align:text-bottom;animation:vxBlink 1s steps(2) infinite}',
    '@keyframes vxBlink{50%{opacity:0}}',

    /* ---- composer: orb's #cr, given the console focus ring ---- */
    '#cr{background:#080d16cc!important;border:1px solid #ffffff1f!important;',
    'border-radius:16px!important;padding:7px 8px 7px 13px!important;',
    'display:flex;align-items:flex-end;gap:8px;backdrop-filter:blur(14px);',
    'transition:border-color .18s,box-shadow .18s}',
    '#cr:focus-within{border-color:' + T.ring + '!important;',
    'box-shadow:0 0 0 3px ' + T.ring + '33!important}',
    '#ci{flex:1;background:none;border:none;outline:none;color:#e5eaf2;',
    'font:14px/1.5 ui-sans-serif,system-ui,sans-serif;resize:none;',
    'max-height:120px;overflow-y:auto;padding:4px 0;scrollbar-width:thin}',
    '#ci::placeholder{color:' + T.text3 + '}',
    '#cs{border:none;border-radius:10px;width:30px;height:30px;flex:none;',
    'background:#e5eaf2;color:#0b1020;font:15px/1 ui-sans-serif,sans-serif;',
    'cursor:pointer;transition:.15s;display:grid;place-items:center;padding:0}',
    '#cs:hover{background:#fff}',
    '#cs:disabled{background:#ffffff1f;color:' + T.text3 + ';cursor:default}',
    '#cs.busy{animation:vxPulse 1.1s ease-in-out infinite}',
    '@keyframes vxPulse{50%{opacity:.45}}',

    /* composer footer chips */
    '.vx-cfoot{display:flex;align-items:center;gap:6px;margin-top:6px;',
    'font:10px ui-monospace,monospace;color:' + T.text3 + '}',
    '.vx-pill{display:inline-flex;align-items:center;gap:4px;background:#ffffff0d;',
    'border:1px solid #ffffff14;border-radius:999px;padding:2.5px 8px;color:#cbd5e1}',
    '.vx-pill .dot{width:5px;height:5px;border-radius:50%;background:#2aae5b}',
    '.vx-pill.bad .dot{background:#f85149}',

    /* jump-to-bottom chip */
    '.vx-jump{position:absolute;left:50%;transform:translateX(-50%);bottom:100%;',
    'background:#0d1421e6;border:1px solid #ffffff1f;border-radius:999px;',
    'padding:4px 11px;font:11px ui-sans-serif,sans-serif;color:#e5eaf2;',
    'cursor:pointer;display:none;box-shadow:0 4px 14px #0008;z-index:6;',
    'backdrop-filter:blur(10px)}',
    '.vx-jump.on{display:block}',
    '.vx-jump{pointer-events:auto}',
    '.vx-jump:hover{background:#182234}',
    /* error: visibly not a reply */
    '.b.vx-err{border-color:#7f1d1d!important;background:#3a2222d9!important;',
    'color:#fca5a5!important;box-shadow:none!important;font-size:13px}',
    '.b.vx-err b{color:#ff7b72}'
  ].join('');

  var style = document.createElement('style');
  style.textContent = CSS;
  document.head.appendChild(style);

  /* ---------------- markdown → DOM (no innerHTML on model text) ---------------- */
  function inline(text) {
    /* Escape first: model output is data, never markup. */
    var frag = document.createDocumentFragment();
    var pattern = /(`[^`]+`|\*\*[^*]+\*\*|\*[^*]+\*|\[[^\]]+\]\((https?:\/\/[^)\s]+)\))/g;
    var last = 0;
    var m;
    while ((m = pattern.exec(text)) !== null) {
      if (m.index > last) frag.appendChild(document.createTextNode(text.slice(last, m.index)));
      var tok = m[0];
      if (tok.charAt(0) === '`') {
        var c = document.createElement('code');
        c.textContent = tok.slice(1, -1);
        frag.appendChild(c);
      } else if (tok.slice(0, 2) === '**') {
        var b = document.createElement('strong');
        b.textContent = tok.slice(2, -2);
        frag.appendChild(b);
      } else if (tok.charAt(0) === '*') {
        var em = document.createElement('em');
        em.textContent = tok.slice(1, -1);
        frag.appendChild(em);
      } else {
        var lm = /^\[([^\]]+)\]\((https?:\/\/[^)\s]+)\)$/.exec(tok);
        if (lm) {
          var a = document.createElement('a');
          a.textContent = lm[1];
          a.href = lm[2];
          a.target = '_blank';
          a.rel = 'noopener noreferrer';
          frag.appendChild(a);
        } else {
          frag.appendChild(document.createTextNode(tok));
        }
      }
      last = m.index + tok.length;
    }
    if (last < text.length) frag.appendChild(document.createTextNode(text.slice(last)));
    return frag;
  }

  function render(text) {
    var root = document.createDocumentFragment();
    var lines = String(text).split('\n');
    var i = 0;

    while (i < lines.length) {
      var line = lines[i];

      /* fenced code */
      var fence = /^```(\w*)\s*$/.exec(line);
      if (fence) {
        var lang = fence[1] || 'code';
        var body = [];
        i++;
        while (i < lines.length && !/^```\s*$/.test(lines[i])) { body.push(lines[i]); i++; }
        i++; /* closing fence */
        root.appendChild(codeBlock(body.join('\n'), lang));
        continue;
      }

      /* heading */
      var h = /^(#{1,3})\s+(.*)$/.exec(line);
      if (h) {
        var el = document.createElement('h' + h[1].length);
        el.appendChild(inline(h[2]));
        root.appendChild(el);
        i++;
        continue;
      }

      /* hr */
      if (/^---+$/.test(line.trim())) {
        root.appendChild(document.createElement('hr'));
        i++;
        continue;
      }

      /* blockquote */
      if (/^>\s?/.test(line)) {
        var q = document.createElement('blockquote');
        var ql = [];
        while (i < lines.length && /^>\s?/.test(lines[i])) {
          ql.push(lines[i].replace(/^>\s?/, ''));
          i++;
        }
        q.appendChild(inline(ql.join(' ')));
        root.appendChild(q);
        continue;
      }

      /* lists */
      if (/^\s*[-*+]\s+/.test(line) || /^\s*\d+\.\s+/.test(line)) {
        var ordered = /^\s*\d+\.\s+/.test(line);
        var list = document.createElement(ordered ? 'ol' : 'ul');
        var re = ordered ? /^\s*\d+\.\s+/ : /^\s*[-*+]\s+/;
        while (i < lines.length && re.test(lines[i])) {
          var li = document.createElement('li');
          li.appendChild(inline(lines[i].replace(re, '')));
          list.appendChild(li);
          i++;
        }
        root.appendChild(list);
        continue;
      }

      /* paragraph: consume until blank / block start */
      if (line.trim() === '') { i++; continue; }
      var para = [];
      while (i < lines.length && lines[i].trim() !== '' &&
             !/^```/.test(lines[i]) && !/^#{1,3}\s/.test(lines[i]) &&
             !/^\s*[-*+]\s+/.test(lines[i]) && !/^\s*\d+\.\s+/.test(lines[i]) &&
             !/^>\s?/.test(lines[i]) && !/^---+$/.test(lines[i].trim())) {
        para.push(lines[i]);
        i++;
      }
      var p = document.createElement('p');
      p.appendChild(inline(para.join('\n')));
      root.appendChild(p);
    }
    return root;
  }

  function codeBlock(code, lang) {
    var wrap = document.createElement('div');
    wrap.className = 'vx-code';

    var head = document.createElement('div');
    head.className = 'vx-code-h';
    var lbl = document.createElement('span');
    lbl.textContent = lang;
    head.appendChild(lbl);

    var copy = document.createElement('button');
    copy.type = 'button';
    copy.textContent = 'copy';
    copy.addEventListener('click', function () {
      copyText(code, copy, 'copy', 'copied');
    });
    head.appendChild(copy);
    wrap.appendChild(head);

    var pre = document.createElement('pre');
    var c = document.createElement('code');
    c.textContent = code;
    pre.appendChild(c);
    wrap.appendChild(pre);
    return wrap;
  }

  function copyText(text, btn, idle, done) {
    var finish = function (ok) {
      if (!btn) return;
      btn.textContent = ok ? done : 'failed';
      setTimeout(function () { btn.textContent = idle; }, 1200);
    };
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(function () { finish(true); },
        function () { finish(false); });
    } else {
      finish(false);
    }
  }

  /* ---------------- message construction ---------------- */
  /* The orb's own bubble classes. `.b` carries the glass, blur, --oc accent and
     `up` entrance; `.user` right-aligns. This is why the look is unchanged. */
  function messageEl(kind) {
    var row = document.createElement('div');
    row.className = 'vx-msg ' + kind;
    var bubble = document.createElement('div');
    bubble.className = 'b ' + (kind === 'user' ? 'user' : 'agent');
    row.appendChild(bubble);
    return { row: row, bubble: bubble };
  }

  function stamp() {
    var d = new Date();
    return ('0' + d.getHours()).slice(-2) + ':' + ('0' + d.getMinutes()).slice(-2);
  }

  var msgs = document.getElementById('msgs');

  function append(kind, node) {
    if (!msgs) return null;
    msgs.appendChild(node);
    msgs.scrollTop = msgs.scrollHeight;
    return node;
  }

  /* ---------------- AgentOrb.say, upgraded ---------------- */
  /* The orb's own say() creates a `.b` bubble and sets textContent. We keep the
     bubble (so the look and its entrance animation are untouched) and replace
     the plain text with rendered markdown, then add the meta row. */
  var orbSay = typeof orb.say === 'function' ? orb.say : null;

  function upgrade(handle, kind, text) {
    if (!handle || !handle.el) return handle;
    var el = handle.el;
    el.textContent = '';
    el.appendChild(render(text == null ? '' : String(text)));

    /* meta row lives beside the bubble. When the orb appends bubbles straight
       into #msgs the parent is the transcript itself — appending a meta row there
       would interleave it with messages, so wrap the bubble in its own row. */
    var row = el.parentElement;
    if (row && row.id === 'msgs') {
      var wrapper = document.createElement('div');
      wrapper.className = 'vx-rowwrap';
      wrapper.style.cssText = 'display:flex;flex-direction:column;width:100%';
      row.insertBefore(wrapper, el);
      wrapper.appendChild(el);
      row = wrapper;
    }
    if (row) {
      var old = row.querySelector('.vx-meta');
      if (old) old.remove();
      var meta = document.createElement('div');
      meta.className = 'vx-meta';

      var t = document.createElement('span');
      t.textContent = stamp();
      meta.appendChild(t);

      var sep = document.createElement('span');
      sep.className = 'sep';
      sep.textContent = '·';
      meta.appendChild(sep);

      var cp = document.createElement('button');
      cp.className = 'vx-act';
      cp.type = 'button';
      cp.textContent = 'copy';
      cp.addEventListener('click', function () {
        copyText(String(text == null ? '' : text), cp, 'copy', 'copied');
      });
      meta.appendChild(cp);

      if (kind !== 'user') {
        var sp = document.createElement('button');
        sp.className = 'vx-act';
        sp.type = 'button';
        sp.textContent = 'speak';
        sp.addEventListener('click', function () {
          try {
            var u = new SpeechSynthesisUtterance(String(text == null ? '' : text));
            speechSynthesis.speak(u);
          } catch (e) { /* no TTS */ }
        });
        meta.appendChild(sp);
      }
      row.appendChild(meta);
    }
    if (msgs) msgs.scrollTop = msgs.scrollHeight;
    return handle;
  }

  function say(role, text) {
    var kind = role === 'user' ? 'user' : 'agent';

    /* Use the orb's own say when it exists — its bubble, its animation, its
       scroll behaviour. Fall back to building the same markup if it does not. */
    var handle = null;
    if (orbSay) {
      try { handle = orbSay.call(orb, role, text); } catch (e) { handle = null; }
    }
    if (!handle || !handle.el) {
      var made = messageEl(kind);
      append(kind, made.row);
      handle = {
        el: made.bubble,
        set: function (next) {
          made.bubble.textContent = '';
          made.bubble.appendChild(render(next == null ? '' : String(next)));
          if (msgs) msgs.scrollTop = msgs.scrollHeight;
        }
      };
    } else if (typeof handle.set === 'function') {
      /* Keep .set() working on rendered content, not plain text. */
      var rawSet = handle.set.bind(handle);
      handle.set = function (next) {
        handle.el.textContent = '';
        handle.el.appendChild(render(next == null ? '' : String(next)));
        if (msgs) msgs.scrollTop = msgs.scrollHeight;
      };
      void rawSet;
    }

    return upgrade(handle, kind, text);
  }

  orb.say = say;

  /* ---------------- public API for the bridge ---------------- */
  window.ZionChat = {
    /** Append an error. Never rendered as an agent reply. */
    error: function (title, detail) {
      var made = messageEl('error');
      made.bubble.className = 'b agent vx-err';
      var b = document.createElement('b');
      b.textContent = title;
      made.bubble.appendChild(b);
      if (detail) {
        made.bubble.appendChild(document.createElement('br'));
        made.bubble.appendChild(document.createTextNode(String(detail)));
      }
      append('error', made.row);
      return made.row;
    },

    /** Append a tool-call card. */
    tool: function (name, args, result, ok) {
      var wrap = document.createElement('div');
      wrap.className = 'vx-tool' + (ok === false ? ' bad' : ok ? ' ok' : '');

      var head = document.createElement('div');
      head.className = 'vx-tool-h';
      var chev = document.createElement('span');
      chev.className = 'chev';
      chev.textContent = '▶';
      head.appendChild(chev);
      var nm = document.createElement('span');
      nm.className = 'nm';
      nm.textContent = name;
      head.appendChild(nm);
      var st = document.createElement('span');
      st.className = 'st';
      st.textContent = ok === false ? 'failed' : ok ? 'done' : 'ran';
      head.appendChild(st);
      head.addEventListener('click', function () { wrap.classList.toggle('open'); });
      wrap.appendChild(head);

      var body = document.createElement('div');
      body.className = 'vx-tool-b';
      if (args) body.textContent = 'args: ' + (typeof args === 'string' ? args : JSON.stringify(args));
      if (result != null) {
        body.appendChild(document.createElement('br'));
        body.appendChild(document.createTextNode('→ ' + (typeof result === 'string' ? result : JSON.stringify(result))));
      }
      wrap.appendChild(body);

      if (msgs) {
        var host = msgs.lastElementChild;
        if (host && host.querySelector && host.querySelector('.vx-bubble')) {
          host.querySelector('.vx-bubble').appendChild(wrap);
          msgs.scrollTop = msgs.scrollHeight;
        } else {
          var made = messageEl('agent');
          made.bubble.appendChild(wrap);
          append('agent', made.row);
        }
      }
      return wrap;
    },

    /** Show the streaming caret in a fresh assistant bubble; returns a sink. */
    stream: function () {
      var made = messageEl('agent');
      var caret = document.createElement('span');
      caret.className = 'vx-caret';
      made.bubble.appendChild(caret);
      append('agent', made.row);

      var buffer = '';
      return {
        push: function (chunk) {
          buffer += chunk;
          made.bubble.replaceChildren();
          made.bubble.appendChild(render(buffer));
          made.bubble.appendChild(caret);
          if (msgs) msgs.scrollTop = msgs.scrollHeight;
        },
        end: function () {
          if (caret.parentNode) caret.parentNode.removeChild(caret);
          if (!buffer) made.bubble.appendChild(document.createTextNode('(empty reply)'));
        },
        get text() { return buffer; }
      };
    },

    /** Clear the transcript. */
    clear: function () {
      if (msgs) msgs.replaceChildren();
    },

    /** Composer state: disabled + pulsing while a turn is in flight. */
    busy: function (on) {
      var send = document.getElementById('cs');
      if (send) {
        send.disabled = !!on;
        send.classList.toggle('busy', !!on);
      }
    },

    tokens: T
  };

  /* ---------------- composer polish ---------------- */
  var input = document.getElementById('ci');
  var row = document.getElementById('cr');
  var send = document.getElementById('cs');

  if (send) {
    send.textContent = '↑';
    send.setAttribute('aria-label', 'Send');
  }

  if (input && row) {
    /* CRITICAL: the orb's own send() closed over the ORIGINAL #ci element
     * (`const msgs=$('msgs'),ci=$('ci')` at parse time). Replacing that node
     * silently breaks sending — the handler keeps reading the detached input and
     * sees an empty value, so every send returns early and nothing happens.
     *
     * So the original stays in the DOM as the source of truth and a textarea
     * mirrors into it. Multi-line typing, working transport.
     */
    var real = input;
    real.style.display = 'none';
    real.setAttribute('aria-hidden', 'true');

    var ta = document.createElement('textarea');
    ta.id = 'ci-vis';
    ta.rows = 1;
    ta.placeholder = real.placeholder || 'Message Zion…';
    ta.setAttribute('aria-label', 'Message');
    ta.autocomplete = 'off';
    ta.value = real.value || '';

    row.insertBefore(ta, real);

    var mirror = function () { real.value = ta.value; };
    var autosize = function () {
      ta.style.height = 'auto';
      ta.style.height = Math.min(120, ta.scrollHeight) + 'px';
    };

    ta.addEventListener('input', function () { mirror(); autosize(); });
    autosize();

    ta.addEventListener('keydown', function (e) {
      e.stopPropagation();
      if (e.key === 'Enter' && !e.shiftKey) {
        e.preventDefault();
        mirror();
        if (send) send.click();
        ta.value = '';
        mirror();
        autosize();
      } else if (e.key === 'Escape') {
        ta.blur();
      }
    });

    /* Clear the visible box after the orb's send() clears the hidden one. */
    if (send) {
      send.addEventListener('click', function () {
        setTimeout(function () { ta.value = ''; mirror(); autosize(); }, 0);
      });
    }

    /* footer chips: model + session, from the real server */
    var foot = document.createElement('div');
    foot.className = 'vx-cfoot';
    var modelPill = document.createElement('span');
    modelPill.className = 'vx-pill';
    var dot = document.createElement('span');
    dot.className = 'dot';
    modelPill.appendChild(dot);
    var mlabel = document.createElement('span');
    mlabel.textContent = 'model';
    modelPill.appendChild(mlabel);
    foot.appendChild(modelPill);

    fetch('/api/config', { headers: { accept: 'application/json' } })
      .then(function (r) { return r.json(); })
      .then(function (c) {
        mlabel.textContent = c.model || 'model';
        modelPill.classList.toggle('bad', !c.api_key_present);
        modelPill.title = c.api_key_present
          ? 'key ' + c.api_key_env + ' present'
          : 'key ' + c.api_key_env + ' MISSING — chat will fail';
      })
      .catch(function () {
        mlabel.textContent = 'model unknown';
        modelPill.classList.add('bad');
      });

    row.parentNode.insertBefore(foot, row.nextSibling);
  }

  /* ---------------- replace the orb's placeholder greeting ---------------- */
  /* Agent_Orb_2.html ships `say('agent', 'Type a message here. Press C to hide
     this chat.')`. That is a demo string, not a greeting. Clear it and let the
     bridge's real "Connected to the Rust Zion server." be the first message. */
  if (msgs) {
    /* The orb appends `.b` bubbles DIRECTLY to #msgs, so a bubble's parentElement
       IS the transcript. Removing `parentElement` here deletes #msgs itself and
       the chat goes permanently blank — remove the bubble, never its parent. */
    Array.prototype.forEach.call(msgs.querySelectorAll('.b.agent'), function (b) {
      if (/Type a message here\./.test(b.textContent)) b.remove();
    });
  }

  /* ---------------- take the orb's demo state controls off the canvas ---------------- */
  /* Agent_Orb_2.html ships `cv.onclick=()=>O.setState(ST[(st+1)%4])` and binds
     q/w/e/r to jump straight to a state. Those are demo affordances: in a real
     agent, idle/listening/thinking/speaking are driven by the turn lifecycle,
     not chosen by the user. A canvas that lies about the agent's state is the
     same defect as a panel that shows numbers it never fetched.
     Variant switching and the real microphone are untouched. */
  var cv = document.getElementById('c');
  if (cv) {
    cv.onclick = function () {
      var ci = document.getElementById('ci');
      if (ci) ci.focus();
    };
    cv.style.cursor = 'text';
  }

  var DEMO = { q: 1, w: 1, e: 1, r: 1, ' ': 1 };
  window.addEventListener('keydown', function (e) {
    var t = e.target;
    if (t && (t.tagName === 'INPUT' || t.tagName === 'TEXTAREA')) return;
    var k = e.key && e.key.length === 1 ? e.key.toLowerCase() : e.key;
    if (DEMO[k] || e.code === 'Space') {
      e.stopImmediatePropagation();
      if (e.code === 'Space') e.preventDefault();
    }
  }, true);

  /* ---------------- upgrade bubbles that already exist ---------------- */
  /* The orb calls say('agent', 'Type a message here…') inline at parse time, so
     that greeting is plain text by the time this module loads. Render it. */
  if (msgs) {
    Array.prototype.forEach.call(msgs.children, function (child) {
      var bubble = child.classList && child.classList.contains('b')
        ? child
        : child.querySelector && child.querySelector('.b');
      if (!bubble || bubble.querySelector('.vx-meta')) return;
      var kind = bubble.classList.contains('user') ? 'user' : 'agent';
      upgrade({ el: bubble }, kind, bubble.textContent);
    });
  }

  /* ---------------- jump to bottom ---------------- */
  if (msgs) {
    var jump = document.createElement('button');
    jump.className = 'vx-jump';
    jump.type = 'button';
    jump.textContent = '↓ latest';
    jump.addEventListener('click', function () {
      msgs.scrollTop = msgs.scrollHeight;
      jump.classList.remove('on');
    });
    /* Anchor above the composer: #cr is the input row, so bottom:100% of a
       wrapper around it sits exactly at the transcript's lower edge. Appending to
       #chat with a fixed offset put the chip on top of the last message. */
    var cr = document.getElementById('cr');
    if (cr && cr.parentElement) {
      var wrap = document.createElement('div');
      wrap.style.cssText = 'position:relative;width:100%';
      cr.parentElement.insertBefore(wrap, cr);
      wrap.appendChild(cr);
      wrap.appendChild(jump);
    } else {
      jump.style.position = 'fixed';
      jump.style.bottom = '200px';
      document.body.appendChild(jump);
    }
    msgs.addEventListener('scroll', function () {
      var atBottom = msgs.scrollHeight - msgs.scrollTop - msgs.clientHeight < 60;
      jump.classList.toggle('on', !atBottom);
    });
  }
})();
