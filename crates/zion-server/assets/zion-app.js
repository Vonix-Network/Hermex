/* Zion Zion controller.
 *
 * The orb engine (orb-core.js) owns the canvas, the 20 variants, the state
 * machine and audio analysis. This file owns everything around it: the
 * conversation, the console mount, and the wiring to the Rust server.
 *
 * Three rules carried through:
 *   1. Model output is data. It is rendered through a DOM builder, never
 *      innerHTML, so a reply containing markup cannot inject anything.
 *   2. The orb state comes from the turn lifecycle. There is no control that
 *      sets `thinking` or `speaking` by hand.
 *   3. A failure says so in red, in the transcript and in the status strip. An
 *      empty box is a lie.
 */
(function () {
  'use strict';

  var $ = function (id) { return document.getElementById(id); };
  var orb = window.AgentOrb;
  var Api = window.ZionApi;
  var Ui = window.ZionUi;
  var Console = window.ZionConsole;

  if (!orb) {
    console.error('[zion] AgentOrb missing — orb-core.js did not load');
    return;
  }
  if (!Api || !Ui || !Console) {
    console.error('[zion] console modules missing');
    return;
  }

  var state = Api.state;
  var msgs = $('msgs');
  var busy = false;
  /** Set when the voice module took over the speaking → idle transition. */
  var voiceHandlesState = false;
  /** Set when the turn ended in a visible failure; the settle path must not clear it. */
  var turnFailed = false;

  /* ------------------------------------------------------------------ *
   * markdown → DOM (no innerHTML anywhere in the path)
   * ------------------------------------------------------------------ */
  function el(tag, cls) {
    var n = document.createElement(tag);
    if (cls) n.className = cls;
    return n;
  }

  function inline(text, parent) {
    /* Handles `code`, **bold**, *em*, [link](url) in one pass. */
    var i = 0;
    while (i < text.length) {
      var rest = text.slice(i);

      var code = rest.match(/^`([^`]+)`/);
      if (code) {
        parent.appendChild(el('code')).textContent = code[1];
        i += code[0].length;
        continue;
      }

      var bold = rest.match(/^\*\*([^*]+)\*\*/);
      if (bold) {
        parent.appendChild(el('strong')).textContent = bold[1];
        i += bold[0].length;
        continue;
      }

      var em = rest.match(/^\*([^*]+)\*/);
      if (em) {
        parent.appendChild(el('em')).textContent = em[1];
        i += em[0].length;
        continue;
      }

      var link = rest.match(/^\[([^\]]+)\]\(([^)\s]+)\)/);
      if (link) {
        /* Only http(s) becomes a live link. javascript:, data:, file: stay text. */
        if (/^https?:\/\//i.test(link[2])) {
          var a = el('a');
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

      var next = rest.slice(1).search(/[`*\[`]/);
      var run = next === -1 ? rest : rest.slice(0, next + 1);
      parent.appendChild(document.createTextNode(run));
      i += run.length;
    }
  }

  function render(md) {
    var root = document.createDocumentFragment();
    var lines = String(md == null ? '' : md).replace(/\r\n/g, '\n').split('\n');
    var i = 0;

    while (i < lines.length) {
      var line = lines[i];

      /* fenced code */
      var fence = line.match(/^```(\w*)/);
      if (fence) {
        var lang = fence[1] || '';
        var body = [];
        i++;
        while (i < lines.length && !/^```/.test(lines[i])) body.push(lines[i++]);
        i++;

        var wrap = el('div', 'vx-code');
        var head = el('div', 'vx-code-h');
        head.appendChild(document.createTextNode(lang || 'code'));
        var cp = el('button');
        cp.type = 'button';
        cp.textContent = 'copy';
        cp.addEventListener('click', function () {
          var t = body.join('\n');
          (navigator.clipboard ? navigator.clipboard.writeText(t) : Promise.reject())
            .then(function () {
              cp.textContent = 'copied';
              setTimeout(function () { cp.textContent = 'copy'; }, 1400);
            }, function () {
              cp.textContent = 'copy failed';
              setTimeout(function () { cp.textContent = 'copy'; }, 1400);
            });
        });
        head.appendChild(cp);
        var pre = el('pre');
        pre.appendChild(el('code')).textContent = body.join('\n');
        wrap.appendChild(head);
        wrap.appendChild(pre);
        root.appendChild(wrap);
        continue;
      }

      var h = line.match(/^(#{1,3})\s+(.*)$/);
      if (h) {
        var node = el('h' + h[1].length);
        inline(h[2], node);
        root.appendChild(node);
        i++;
        continue;
      }

      if (/^\s*(---|\*\*\*)\s*$/.test(line)) {
        root.appendChild(el('hr'));
        i++;
        continue;
      }

      if (/^>\s?/.test(line)) {
        var q = el('blockquote');
        var parts = [];
        while (i < lines.length && /^>\s?/.test(lines[i])) {
          parts.push(lines[i++].replace(/^>\s?/, ''));
        }
        inline(parts.join(' '), q);
        root.appendChild(q);
        continue;
      }

      if (/^\s*\d+\.\s+/.test(line)) {
        var list = el('ol');
        while (i < lines.length && /^\s*\d+\.\s+/.test(lines[i])) {
          var li = el('li');
          inline(lines[i++].replace(/^\s*\d+\.\s+/, ''), li);
          list.appendChild(li);
        }
        root.appendChild(list);
        continue;
      }

      if (/^\s*[-*]\s+/.test(line)) {
        var ul = el('ul');
        while (i < lines.length && /^\s*[-*]\s+/.test(lines[i])) {
          var li2 = el('li');
          inline(lines[i++].replace(/^\s*[-*]\s+/, ''), li2);
          ul.appendChild(li2);
        }
        root.appendChild(ul);
        continue;
      }

      if (!line.trim()) { i++; continue; }

      var p = el('p');
      inline(line, p);
      root.appendChild(p);
      i++;
    }

    return root;
  }

  /* ------------------------------------------------------------------ *
   * conversation
   * ------------------------------------------------------------------ */
  var spoke = false;

  function stamp() {
    var d = new Date();
    return String(d.getHours()).padStart(2, '0') + ':' +
      String(d.getMinutes()).padStart(2, '0');
  }

  function bubble(role, text) {
    var b = el('div', 'b ' + (role === 'user' ? 'user' : 'agent'));
    b.appendChild(render(text));

    var meta = el('div', 'meta');
    meta.appendChild(document.createTextNode(stamp()));

    var cp = el('button');
    cp.type = 'button';
    cp.textContent = 'copy';
    cp.addEventListener('click', function () {
      (navigator.clipboard ? navigator.clipboard.writeText(String(text)) : Promise.reject())
        .then(function () {
          cp.textContent = 'copied';
          setTimeout(function () { cp.textContent = 'copy'; }, 1400);
        }, function () {
          cp.textContent = 'no clipboard';
          setTimeout(function () { cp.textContent = 'copy'; }, 1400);
        });
    });
    meta.appendChild(cp);

    msgs.appendChild(b);
    msgs.appendChild(meta);
    msgs.scrollTop = msgs.scrollHeight;

    return {
      el: b,
      set: function (next) {
        b.textContent = '';
        b.appendChild(render(next));
        msgs.scrollTop = msgs.scrollHeight;
      }
    };
  }

  var nativeSetState = orb.setState.bind(orb);

  /** Mirror the orb's state into the status strip. */
  function paintState(s) {
    $('status-text').textContent = s;
    var dot = $('dot');
    if (s === 'thinking' || s === 'speaking') dot.dataset.state = 'busy';
    else if (s === 'error') dot.dataset.state = 'error';
    else dot.dataset.state = 'idle';
  }

  /** Move the orb. Every state change in the app goes through here. */
  function setState(s) {
    nativeSetState(s);
    paintState(s);
  }

  /* The voice module calls `orb.setState` directly; route it through the same
     painter so the strip and the canvas cannot disagree. */
  orb.setState = function (s) {
    nativeSetState(s);
    paintState(s);
  };

  function fail(title, detail) {
    turnFailed = true;
    var b = bubble('agent', '**' + title + '**\n\n' + detail);
    b.el.classList.add('vx-err');
    setState('error');
    /* Clear the red state after the operator has had a chance to read it, and
       only when no other turn has started in the meantime. */
    setTimeout(function () {
      if (!busy && turnFailed) {
        turnFailed = false;
        setState('idle');
      }
    }, 2400);
    return b;
  }

  function pushTranscript(entry) {
    if (window.ZionChatPanel) window.ZionChatPanel.pushTurn(entry);
  }

  function turn(text) {
    if (busy) return;
    busy = true;
    spoke = false;
    voiceHandlesState = false;
    turnFailed = false;
    Api.setBusy(true);
    $('cs').disabled = true;

    setState('thinking');
    var live = bubble('agent', '…');
    var startedAt = Math.floor(Date.now() / 1000);

    pushTranscript({
      role: 'user',
      text: text,
      at_s: startedAt
    });

    Api.api.chat(text, state.sessionId).then(function (result) {
      if (!result.ok) {
        live.el.remove();
        var detail = result.message;
        if (result.code) detail += '\n\n' + '`' + result.code + '`';
        if (result.reason) detail += '\n\n' + result.reason;
        fail('Turn failed', detail);
        pushTranscript({
          role: 'agent',
          text: 'Turn failed: ' + result.message,
          at_s: Math.floor(Date.now() / 1000),
          error: true,
          meta: { stop_reason: 'error', iterations: 0, tool_calls: 0,
                  input_tokens: 0, output_tokens: 0 }
        });
        return;
      }

      var data = result.value;
      if (data.session_id) Api.setSession(data.session_id);

      var reply = data.reply || data.final_text;
      if (typeof reply !== 'string' || !reply.trim()) {
        live.el.remove();
        fail('Empty reply', 'The server answered 200 but carried no message text.');
        return;
      }

      live.set(reply);
      setState('speaking');
      spoke = true;

      /* Speak the reply through the voice module when it is present.
       *
       * This is an explicit call, not a hook on `orb.say`: the turn path renders
       * through `bubble()`, so a hook on `say` would never fire and the reply
       * would stay silent. When voice is unavailable the state still settles, it
       * just settles on a timer instead of on the utterance's own end event. */
      if (window.ZionVoice && typeof window.ZionVoice.speak === 'function') {
        window.ZionVoice.speak(reply);
        voiceHandlesState = true;
      }

      var meta = {
        stop_reason: data.stop_reason,
        iterations: data.iterations,
        tool_calls: data.tool_calls,
        input_tokens: data.input_tokens,
        output_tokens: data.output_tokens
      };
      Api.setLastTurn(meta);
      pushTranscript({
        role: 'agent',
        text: reply,
        at_s: Math.floor(Date.now() / 1000),
        meta: meta,
        events: []
      });

      /* Refresh the shared session list so every panel sees the new counters. */
      Api.refreshSessions().then(function (refreshed) {
        if (!refreshed.ok) return;
        var current = Api.sessionById(data.session_id);
        if (!current || !current.tool_events) return;
        /* Attach the tool events the server recorded for this turn to the
           transcript entry that produced them. */
        var last = current.last;
        if (last && last.at_s) {
          pushTranscript({
            role: 'agent',
            text: 'Tool activity for this turn',
            at_s: last.at_s,
            events: current.tool_events.slice(-Math.max(1, data.tool_calls || 0)),
            silent: true
          });
        }
      });
    }).catch(function (error) {
      live.el.remove();
      fail('Turn failed', String(error && error.message ? error.message : error));
    }).then(function () {
      busy = false;
      Api.setBusy(false);
      $('cs').disabled = false;
      /* Settle the orb here, inside the settled chain, because this is the first
         point where the outcome is known. The voice module moves speaking → idle
         on the utterance's own end event, which is the real end of the audio; only
         when it is absent does a timer stand in for it. */
      if (turnFailed) {
        /* `fail()` owns the error state and its own timed clear. */
      } else if (!spoke) {
        setState('idle');
      } else if (!voiceHandlesState) {
        setTimeout(function () {
          if (!busy) setState('idle');
        }, 900);
      }
    });
  }

  /* orb-core.js binds its own send() to #cs and #ci — it reads the input, appends
   * a plain `.b user` bubble and then calls AgentOrb.onSend. Fighting that binding
   * means two handlers racing on one input, so we use the documented seam. */
  function upgradeUserBubble() {
    var all = msgs.querySelectorAll('.b.user');
    var last = all[all.length - 1];
    if (!last || last.dataset.upgraded) return;
    last.dataset.upgraded = '1';

    var raw = last.textContent;
    last.textContent = '';
    last.appendChild(render(raw));

    var meta = el('div', 'meta');
    meta.appendChild(document.createTextNode(stamp()));
    var cp = el('button');
    cp.type = 'button';
    cp.textContent = 'copy';
    cp.addEventListener('click', function () {
      (navigator.clipboard ? navigator.clipboard.writeText(raw) : Promise.reject())
        .then(function () {
          cp.textContent = 'copied';
          setTimeout(function () { cp.textContent = 'copy'; }, 1400);
        }, function () {
          cp.textContent = 'no clipboard';
          setTimeout(function () { cp.textContent = 'copy'; }, 1400);
        });
    });
    meta.appendChild(cp);
    last.insertAdjacentElement('afterend', meta);
  }

  orb.onSend = function (text) {
    upgradeUserBubble();
    turn(String(text));
  };

  orb.say = function (role, text) {
    return bubble(role, text);
  };

  /* ------------------------------------------------------------------ *
   * console mount
   * ------------------------------------------------------------------ */
  var consoleEl = $('console');

  function toggleConsole(name) {
    var open = consoleEl.classList.contains('open');
    var current = Console.current();
    if (open && (!name || (current && current.id === name))) {
      consoleEl.classList.remove('open');
      var docks = document.querySelectorAll('.dockbtn');
      for (var i = 0; i < docks.length; i++) docks[i].classList.remove('on');
      return;
    }
    consoleEl.classList.add('open');
    var target = name || (current ? current.id : 'overview');
    Console.open(target);
    var buttons = document.querySelectorAll('.dockbtn');
    for (var j = 0; j < buttons.length; j++) {
      buttons[j].classList.toggle('on', buttons[j].dataset.open === target);
    }
    /* Keep the dock in sync when a panel is opened from inside another panel. */
    var originalOpen = Console.open;
    void originalOpen;
  }

  var dockButtons = document.querySelectorAll('.dockbtn');
  for (var d = 0; d < dockButtons.length; d++) {
    (function (button) {
      button.addEventListener('click', function () {
        toggleConsole(button.dataset.open);
      });
    })(dockButtons[d]);
  }

  $('btn-console').addEventListener('click', function () { toggleConsole(null); });

  /* Re-sync the dock highlight when a panel opens itself (Settings → Diagnostics). */
  var lastPanel = null;
  Api.subscribe(function () {
    var current = Console.current();
    if (!current || current.id === lastPanel) return;
    lastPanel = current.id;
    var buttons = document.querySelectorAll('.dockbtn');
    for (var i = 0; i < buttons.length; i++) {
      buttons[i].classList.toggle('on', buttons[i].dataset.open === current.id);
    }
  });

  Console.mount({ tabs: $('tabs'), host: $('pane-host'), initial: 'overview' });

  /* ------------------------------------------------------------------ *
   * boot: read the live route so the strip is not a guess
   * ------------------------------------------------------------------ */
  /* ------------------------------------------------------------------ *
   * owner sign-in gate
   * ------------------------------------------------------------------ */
  var AuthUi = (function () {
    var gate = $('authgate');
    var lede = $('authgate-lede');
    var setupForm = $('auth-setup');
    var loginForm = $('auth-login');
    var tokenForm = $('auth-token-form');
    var message = $('auth-msg');
    if (!gate) return null;

    function say(text, good) {
      if (!message) return;
      message.textContent = text || '';
      message.className = good ? 'ok' : '';
    }

    function show(which) {
      gate.hidden = false;
      if (setupForm) setupForm.hidden = which !== 'setup';
      if (loginForm) loginForm.hidden = which !== 'login';
      if (lede) {
        lede.textContent =
          which === 'setup'
            ? 'This deployment has no owner yet. Create the account that will control it.'
            : 'Sign in to continue.';
      }
      var focus = which === 'setup' ? $('setup-user') : $('login-user');
      if (focus) focus.focus();
    }

    function hide() {
      gate.hidden = true;
      say('');
    }

    /* After a successful sign-in, re-read the live route and the panels so the
       console paints with authenticated data. */
    function signedIn() {
      hide();
      if (typeof bootStatus === 'function') bootStatus();
      if (window.Console && window.Console.refresh) window.Console.refresh();
    }

    if (setupForm) {
      setupForm.addEventListener('submit', function (event) {
        event.preventDefault();
        var username = $('setup-user').value.trim();
        var password = $('setup-pass').value;
        var confirm = $('setup-pass2').value;
        if (!username) return say('Enter a username.');
        if (password.length < 10) return say('The password must be at least 10 characters.');
        if (password !== confirm) return say('The two passwords do not match.');

        say('Creating the account…', true);
        Api.api.authSetup(username, password).then(function (result) {
          if (result.ok) {
            $('setup-pass').value = '';
            $('setup-pass2').value = '';
            say('Account created. Signing in…', true);
            signedIn();
            return;
          }
          say(result.message);
        });
      });
    }

    if (loginForm) {
      loginForm.addEventListener('submit', function (event) {
        event.preventDefault();
        var username = $('login-user').value.trim();
        var password = $('login-pass').value;
        if (!username || !password) return say('Enter your username and password.');

        say('Signing in…', true);
        Api.api.authLogin(username, password).then(function (result) {
          if (result.ok) {
            $('login-pass').value = '';
            signedIn();
            return;
          }
          say(result.message);
        });
      });
    }

    if (tokenForm) {
      tokenForm.addEventListener('submit', function (event) {
        event.preventDefault();
        var value = $('auth-token').value.trim();
        if (!value) return say('Paste the token from the host first.');
        Api.api.setToken(value);
        $('auth-token').value = '';
        say('Connecting…', true);
        Api.api.overview().then(function (result) {
          if (result.ok) {
            say('Connected.', true);
            signedIn();
          } else {
            Api.api.clearToken();
            say('That token was rejected (' + (result.status || 'no response') + ').');
          }
        });
      });
    }

    return {
      show: show,
      hide: hide,
      /* Ask the server who we are and show the right form. */
      check: function () {
        return Api.api.authStatus().then(function (result) {
          if (!result.ok) {
            /* The status route itself failed: fall back to the login form so the
               operator is not stuck on a blank screen. */
            if (result.code === 'unauthorized') show('login');
            return result;
          }
          var data = result.value;
          if (data.setup_required) {
            show('setup');
          } else if (!data.signed_in) {
            show('login');
          } else {
            hide();
          }
          return result;
        });
      }
    };
  })();

  window.ZionAuth = AuthUi || {
    show: function () {},
    hide: function () {},
    check: function () { return Promise.resolve(null); }
  };


  function bootStatus() {
    Api.api.overview().then(function (result) {
      if (!result.ok) {
        $('status-route').textContent = 'route: unavailable';
        $('status-route').title = result.message;
        /* 401 is not a broken route: the server wants a bearer token, and the
           operator needs to be told that rather than shown empty panels. */
        if (result.code === 'unauthorized' && window.ZionAuth) {
          window.ZionAuth.show('login');
        }
        return;
      }
      var data = result.value;
      $('status-route').textContent = 'route: ' + data.route.provider_route;
      $('status-route').title = data.route.model + ' · ' + data.route.base_url;
      if (!data.route.api_key_present) {
        $('status-route').textContent = 'route: key missing';
        $('status-route').title = data.route.api_key_env + ' is not set';
        $('dot').dataset.state = 'error';
      }
    });
    Api.refreshSessions();
  }

  $('btn-newchat').addEventListener('click', function () {
    Api.api.newSession().then(function (result) {
      if (!result.ok) {
        fail('Could not start a session', result.message);
        return;
      }
      Api.setSession(result.value.session_id);
      msgs.textContent = '';
      if (window.ZionChatPanel) window.ZionChatPanel.reset();
      Api.refreshSessions();
      setState('idle');
      $('ci').focus();
    });
  });

  /* ------------------------------------------------------------------ *
   * voice controls the app owns (zion-voice.js owns the audio)
   * ------------------------------------------------------------------ */
  var SR = window.SpeechRecognition || window.webkitSpeechRecognition;
  var sttBtn = $('stt-toggle');
  if (!SR) {
    sttBtn.textContent = 'STT: unavailable';
    sttBtn.disabled = true;
    sttBtn.title = 'This browser has no SpeechRecognition. Chrome or Edge provides it.';
    sttBtn.classList.remove('on');
  } else {
    sttBtn.textContent = 'STT: browser';
    sttBtn.classList.add('on');
    sttBtn.title = 'Speech recognition runs in this browser; the server has no speech endpoint.';
  }

  /* ------------------------------------------------------------------ *
   * take the demo bindings off the orb
   *
   * orb-core.js ships demo controls: a click cycles states, q/w/e/r jump to a
   * state, space fakes speaking. In a real agent those states are driven by the
   * turn lifecycle, so they are disabled here without touching the reference.
   * Variant switching (1-0, arrows) and the real microphone (M) still work.
   * ------------------------------------------------------------------ */
  var canvas = $('c');
  canvas.onclick = function () { $('ci').focus(); };
  canvas.style.cursor = 'text';

  var DEMO_KEYS = { q: 1, w: 1, e: 1, r: 1 };
  window.addEventListener('keydown', function (event) {
    var t = event.target;
    if (t && (t.id === 'ci' || t.tagName === 'INPUT' || t.tagName === 'TEXTAREA')) {
      /* Ctrl+K still works from the composer. */
      if (event.ctrlKey && (event.key === 'k' || event.key === 'K')) {
        event.preventDefault();
        toggleConsole(null);
      }
      return;
    }
    if (event.ctrlKey && (event.key === 'k' || event.key === 'K')) {
      event.preventDefault();
      toggleConsole(null);
      return;
    }
    if (event.key === 'Escape' && consoleEl.classList.contains('open')) {
      toggleConsole(null);
      return;
    }
    var k = event.key.length === 1 ? event.key.toLowerCase() : event.key;
    if (DEMO_KEYS[k] || event.code === 'Space') {
      event.stopImmediatePropagation();
      if (event.code === 'Space') event.preventDefault();
    }
  }, true);

  /* restore the saved orb before anything paints */
  var saved = 4;
  try { saved = +localStorage.getItem('zion_orb') || 4; } catch (e) { saved = 4; }
  orb.setVariant(saved);
  orb.setHudVisible(false);

  /* orb-core.js ships a demo line and appends it to #msgs at parse time. Drop it,
     and drop the meta row this controller attached to it. */
  Array.prototype.forEach.call(msgs.querySelectorAll('.b.agent'), function (b) {
    if (/Type a message here\./.test(b.textContent)) {
      var next = b.nextElementSibling;
      if (next && next.classList.contains('meta')) next.remove();
      b.remove();
    }
  });

  /* orb-core rewrites document.title on every variant change; this is a full app,
     so put the product name back and keep it. */
  var TITLE = 'Agent Zion';
  Object.defineProperty(document, 'title', {
    configurable: true,
    get: function () { return TITLE; },
    set: function () { /* orb-core tries to rename the page; ignore */ }
  });

  setState('idle');
  /* Ask the server who we are first: an unclaimed deployment shows setup,
     a claimed one shows sign-in, and only an authenticated console paints. */
  if (window.ZionAuth && window.ZionAuth.check) {
    window.ZionAuth.check().then(function () {
      console.log('[zion] ready · orb', saved);
    });
  } else {
    bootStatus();
    console.log('[zion] ready · orb', saved);
  }
  console.log('[zion] ready · orb', saved);
})();
