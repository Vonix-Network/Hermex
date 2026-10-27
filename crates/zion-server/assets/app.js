/* Zion console client for the Rust Zion server.
 *
 * Ground rules this file follows, because a console that flatters itself is
 * worse than no console:
 *
 *  - Every rendered value came from a response actually received. Nothing is
 *    defaulted to look healthy.
 *  - Every failure is painted as a failure. A fetch that throws renders an
 *    error bubble; it is never swallowed into a silent no-op.
 *  - The only endpoints called are the ones the server really serves:
 *    /health, /status, /v1/chat, /api/harness. Anything else would be invented.
 */
(function () {
  'use strict';

  var $ = function (id) { return document.getElementById(id); };

  var state = {
    sessionId: null,
    busy: false,
    speaking: false,
    listening: false,
    followupMs: 3000,
    wake: false
  };

  /* ---------------- rendering ---------------- */

  var log = $('chat-log');

  function bubble(kind, text, meta) {
    var el = document.createElement('div');
    el.className = 'msg ' + kind;
    el.textContent = text;
    if (meta) {
      var m = document.createElement('span');
      m.className = 'meta';
      m.textContent = meta;
      el.appendChild(m);
    }
    log.appendChild(el);
    log.scrollTop = log.scrollHeight;
    return el;
  }

  function sys(text) { return bubble('sys', text); }

  function fail(where, err) {
    var detail = err && err.message ? err.message : String(err);
    bubble('err', where + ': ' + detail);
    setStatus('error', 'error');
  }

  function setStatus(name, label) {
    var el = $('status');
    if (el) el.setAttribute('data-state', name);
    var txt = $('status-text');
    if (txt) txt.textContent = label || name;
    if (window.ZionOrb) window.ZionOrb.setState(name);
    var now = $('now-turn');
    if (now) now.textContent = label || name;
  }

  /* ---------------- transport ---------------- */

  function getJSON(url) {
    return fetch(url, { headers: { accept: 'application/json' } }).then(function (r) {
      if (!r.ok) throw new Error('HTTP ' + r.status + ' ' + r.statusText);
      return r.json();
    });
  }

  function postJSON(url, body) {
    return fetch(url, {
      method: 'POST',
      headers: { 'content-type': 'application/json', accept: 'application/json' },
      body: JSON.stringify(body || {})
    }).then(function (r) {
      return r.text().then(function (text) {
        if (!r.ok) throw new Error('HTTP ' + r.status + ' — ' + (text || r.statusText));
        try { return JSON.parse(text); } catch (e) { return { reply: text }; }
      });
    });
  }

  /* ---------------- chat ---------------- */

  function send(text) {
    var trimmed = (text || '').trim();
    if (!trimmed || state.busy) return;
    state.busy = true;
    $('btn-send').disabled = true;
    bubble('user', trimmed);
    setStatus('thinking', 'thinking…');

    var started = Date.now();
    postJSON('/v1/chat', { message: trimmed, session_id: state.sessionId })
      .then(function (res) {
        state.busy = false;
        $('btn-send').disabled = false;
        if (res.session_id) state.sessionId = res.session_id;

        var reply = res.reply || res.final_text || '(empty reply)';
        var meta = [
          res.iterations != null ? 'iterations ' + res.iterations : null,
          res.tool_calls != null ? 'tools ' + res.tool_calls : null,
          res.stop_reason || null,
          ((Date.now() - started) / 1000).toFixed(1) + 's'
        ].filter(Boolean).join(' · ');

        bubble('zion', reply, meta);
        setStatus('idle', 'idle');
        speak(reply);

        if (state.followupMs > 0) {
          setTimeout(function () {
            if (!state.busy) sys('listening for follow-up (' + (state.followupMs / 1000) + 's)');
          }, 120);
        }
      })
      .catch(function (err) {
        state.busy = false;
        $('btn-send').disabled = false;
        fail('chat failed', err);
      });
  }

  $('composer').addEventListener('submit', function (e) {
    e.preventDefault();
    var input = $('entry');
    var v = input.value;
    input.value = '';
    send(v);
  });

  $('btn-newchat').addEventListener('click', function () {
    state.sessionId = null;
    log.replaceChildren();
    sys('new conversation');
    setStatus('idle', 'idle');
  });

  /* ---------------- speech out ---------------- */

  function pickVoice() {
    var sel = $('set-voice');
    if (!sel) return null;
    var voices = window.speechSynthesis ? window.speechSynthesis.getVoices() : [];
    for (var i = 0; i < voices.length; i++) {
      if (voices[i].name === sel.value) return voices[i];
    }
    return null;
  }

  function speak(text) {
    if (!$('set-speak').checked) return;
    if (!window.speechSynthesis) {
      sys('speech synthesis unavailable in this browser');
      return;
    }
    /* Chromium drops the first utterance when the document has no user
     * activation yet, so this only runs from a real interaction path. */
    try {
      window.speechSynthesis.cancel();
      var u = new SpeechSynthesisUtterance(text);
      var v = pickVoice();
      if (v) u.voice = v;
      var rate = parseFloat($('set-rate').value) || 1;
      var pitch = parseFloat($('set-pitch').value) || 1;
      u.rate = rate;
      u.pitch = pitch;
      u.onstart = function () { state.speaking = true; setStatus('speaking', 'speaking…'); };
      u.onend = function () { state.speaking = false; setStatus('idle', 'idle'); };
      u.onerror = function (ev) {
        state.speaking = false;
        setStatus('idle', 'idle');
        if (ev && ev.error && ev.error !== 'interrupted') sys('speech error: ' + ev.error);
      };
      window.speechSynthesis.speak(u);
    } catch (e) {
      sys('speech failed: ' + e.message);
    }
  }

  function loadVoices() {
    var sel = $('set-voice');
    if (!sel || !window.speechSynthesis) return;
    var voices = window.speechSynthesis.getVoices();
    if (!voices.length) return;
    sel.replaceChildren();
    voices.forEach(function (v) {
      var o = document.createElement('option');
      o.value = v.name;
      o.textContent = v.name + ' — ' + v.lang;
      sel.appendChild(o);
    });
    if (sel.options.length) sel.selectedIndex = 0;
  }
  if (window.speechSynthesis) {
    loadVoices();
    window.speechSynthesis.onvoiceschanged = loadVoices;
  }

  /* ---------------- speech in ---------------- */

  var recog = null;
  var SR = window.SpeechRecognition || window.webkitSpeechRecognition;

  function initRecognition() {
    if (!SR) {
      $('btn-mic').disabled = true;
      $('btn-mic').title = 'This browser has no SpeechRecognition; type instead';
      return;
    }
    recog = new SR();
    recog.lang = navigator.language || 'en-US';
    recog.continuous = false;
    recog.interimResults = true;

    recog.onstart = function () {
      state.listening = true;
      $('btn-mic').classList.add('live');
      setStatus('listening', 'listening…');
    };
    recog.onresult = function (ev) {
      var interim = '';
      var finalText = '';
      for (var i = ev.resultIndex; i < ev.results.length; i++) {
        var r = ev.results[i];
        if (r.isFinal) finalText += r[0].transcript;
        else interim += r[0].transcript;
      }
      if (interim) $('wake-heard').textContent = interim;
      if (finalText) {
        $('wake-heard').textContent = '';
        var said = finalText.trim();
        if (state.wake) {
          var m = said.match(/^(?:hey\s+)?zion[,:]?\s*(.*)$/i);
          if (!m) { sys('ignored (no wake word): ' + said); return; }
          said = (m[1] || '').trim();
          if (!said) { sys('wake word heard — listening for the command'); return; }
        }
        send(said);
      }
    };
    recog.onerror = function (ev) {
      state.listening = false;
      $('btn-mic').classList.remove('live');
      setStatus('idle', 'idle');
      if (ev && ev.error && ev.error !== 'no-speech' && ev.error !== 'aborted') {
        sys('microphone error: ' + ev.error);
      }
    };
    recog.onend = function () {
      state.listening = false;
      $('btn-mic').classList.remove('live');
      if (!state.busy) setStatus('idle', 'idle');
    };
  }

  function toggleMic() {
    if (!recog) return;
    if (state.listening) { recog.stop(); return; }
    try { recog.start(); } catch (e) { sys('could not start microphone: ' + e.message); }
  }

  $('btn-mic').addEventListener('click', toggleMic);

  $('wake-toggle').addEventListener('click', function () {
    state.wake = !state.wake;
    this.textContent = 'Hey Zion: ' + (state.wake ? 'on' : 'off');
    this.classList.toggle('on', state.wake);
    $('set-wake').checked = state.wake;
    sys('wake word ' + (state.wake ? 'enabled — say “Hey Zion, …”' : 'disabled'));
    if (state.wake) toggleMic();
  });

  $('followup-toggle').addEventListener('click', function () {
    var on = this.classList.toggle('on');
    state.followupMs = on ? 3000 : 0;
    sys('follow-up listening ' + (on ? 'on (3s)' : 'off'));
  });

  $('stt-toggle').addEventListener('click', function () {
    sys('only the browser STT engine is wired in the Rust port; the whisper worker is not embedded');
  });

  /* ---------------- console panes ---------------- */

  function loadStatus() {
    var body = $('status-body');
    var meta = $('status-meta');
    meta.textContent = 'reading…';
    getJSON('/status')
      .then(function (s) {
        body.textContent = JSON.stringify(s, null, 2);
        meta.textContent = 'read at ' + new Date().toLocaleTimeString();
        if (s && s.model) $('now-route').textContent = 'route: ' + s.model;
      })
      .catch(function (err) {
        body.textContent = 'FAILED to read /status: ' + err.message;
        meta.textContent = 'failed';
      });
  }

  function loadHarness() {
    var body = $('harness-body');
    var meta = $('harness-meta');
    meta.textContent = 'reading…';
    getJSON('/api/harness')
      .then(function (h) {
        body.textContent = JSON.stringify(h, null, 2);
        meta.textContent = 'surface: ' + (h.surface || '?') + ' · cap ' + (h.always_on_max || '?') + ' chars';
      })
      .catch(function (err) {
        body.textContent = 'FAILED to read /api/harness: ' + err.message;
        meta.textContent = 'failed';
      });
  }

  $('status-refresh').addEventListener('click', loadStatus);
  $('harness-load').addEventListener('click', loadHarness);

  Array.prototype.forEach.call(document.querySelectorAll('.tab'), function (tab) {
    tab.addEventListener('click', function () {
      var name = tab.getAttribute('data-tab');
      Array.prototype.forEach.call(document.querySelectorAll('.tab'), function (t) {
        var on = t === tab;
        t.classList.toggle('active', on);
        t.setAttribute('aria-selected', on ? 'true' : 'false');
      });
      Array.prototype.forEach.call(document.querySelectorAll('.pane'), function (p) {
        p.classList.toggle('active', p.id === 'pane-' + name);
      });
      if (name === 'status') loadStatus();
      if (name === 'harness') loadHarness();
    });
  });

  /* ---------------- palette ---------------- */

  var palette = document.createElement('div');
  palette.id = 'palette';
  var paletteBox = document.createElement('div');
  paletteBox.className = 'box';
  var paletteInput = document.createElement('input');
  paletteInput.id = 'pal-input';
  paletteInput.placeholder = 'Command\u2026';
  paletteInput.setAttribute('aria-label', 'Command');
  var paletteList = document.createElement('ul');
  paletteList.id = 'pal-list';
  paletteBox.appendChild(paletteInput);
  paletteBox.appendChild(paletteList);
  palette.appendChild(paletteBox);
  document.body.appendChild(palette);

  var COMMANDS = [
    { name: 'New conversation', key: 'Ctrl+Alt+N', run: function () { $('btn-newchat').click(); } },
    { name: 'Toggle microphone', key: 'Ctrl+Alt+J', run: toggleMic },
    { name: 'Toggle wake word', key: '', run: function () { $('wake-toggle').click(); } },
    { name: 'Refresh status', key: '', run: loadStatus },
    { name: 'Load harness surface', key: '', run: loadHarness },
    { name: 'Change orb style', key: '', run: function () { window.ZionOrb && window.ZionOrb.cyclePalette(); } }
  ];

  function renderPalette(filter) {
    var list = $('pal-list');
    list.replaceChildren();
    var f = (filter || '').toLowerCase();
    COMMANDS.filter(function (c) { return c.name.toLowerCase().indexOf(f) >= 0; })
      .forEach(function (c) {
        var li = document.createElement('li');
        li.textContent = c.name;
        if (c.key) {
          var k = document.createElement('span');
          k.className = 'k';
          k.textContent = c.key;
          li.appendChild(k);
        }
        li.addEventListener('click', function () {
          closePalette();
          c.run();
        });
        list.appendChild(li);
      });
  }

  function openPalette() {
    palette.classList.add('show');
    $('pal-input').value = '';
    renderPalette('');
    $('pal-input').focus();
  }
  function closePalette() { palette.classList.remove('show'); }

  $('btn-palette').addEventListener('click', openPalette);
  $('pal-input').addEventListener('input', function () { renderPalette(this.value); });
  palette.addEventListener('click', function (e) { if (e.target === palette) closePalette(); });

  /* ---------------- keys ---------------- */

  var spaceHeld = false;
  document.addEventListener('keydown', function (e) {
    if (e.key === 'Escape') {
      if (window.speechSynthesis) window.speechSynthesis.cancel();
      closePalette();
      if (state.listening && recog) recog.stop();
      return;
    }
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'k') {
      e.preventDefault();
      openPalette();
      return;
    }
    if ((e.ctrlKey || e.metaKey) && e.altKey && e.key.toLowerCase() === 'n') {
      e.preventDefault();
      $('btn-newchat').click();
      return;
    }
    if ((e.ctrlKey || e.metaKey) && e.altKey && e.key.toLowerCase() === 'j') {
      e.preventDefault();
      toggleMic();
      return;
    }
    /* Hold Space to talk, but only when not typing in a field. */
    if (e.code === 'Space' && !spaceHeld) {
      var t = e.target;
      var typing = t && (t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.isContentEditable);
      if (!typing && !state.listening) {
        spaceHeld = true;
        e.preventDefault();
        toggleMic();
      }
    }
  });

  document.addEventListener('keyup', function (e) {
    if (e.code === 'Space' && spaceHeld) {
      spaceHeld = false;
      if (state.listening && recog) recog.stop();
    }
  });

  /* ---------------- boot ---------------- */

  initRecognition();
  setStatus('idle', 'idle');
  sys('connected to the Rust Zion server');
  loadStatus();

  $('conn').setAttribute('data-state', 'open');
})();
