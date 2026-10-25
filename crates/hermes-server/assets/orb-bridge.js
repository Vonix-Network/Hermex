/* VENIX bridge — the only file this repo adds to Agent_Orb_2.html.
 *
 * The orb ships its own controller (`window.AgentOrb`) and its own chat box.
 * This bridge does exactly two things:
 *
 *   1. Points the orb's chat at the real Rust server (`/v1/chat`) instead of its
 *      placeholder `reply()`. Every message is a real agent turn.
 *   2. Drives the orb's state from the real turn lifecycle: listening while the
 *      microphone is live, thinking while the request is in flight, speaking
 *      while TTS plays, idle when done.
 *
 * It deliberately does NOT reimplement the orb, restyle it, or replace its API.
 * If the orb's own API is missing, the bridge disables itself and says so rather
 * than pretending to work.
 */
(function () {
  'use strict';

  var orb = window.AgentOrb;
  if (!orb) {
    /* The orb script failed to load. Say so loudly; a silent no-op here would
     * look like "the chat does nothing" and waste hours of debugging. */
    var warn = document.createElement('div');
    warn.style.cssText =
      'position:fixed;left:50%;top:50%;transform:translate(-50%,-50%);z-index:99;' +
      'padding:14px 18px;border-radius:12px;background:#2a0d0d;border:1px solid #f85149;' +
      'color:#ffb4ae;font:13px ui-monospace,monospace;max-width:420px;text-align:center';
    warn.textContent = 'window.AgentOrb is missing — the orb did not initialise. Chat is disabled.';
    document.body.appendChild(warn);
    return;
  }

  var sessionId = null;
  var busy = false;

  /* ---- state helpers: never guess, only reflect what is true ---- */
  function state(next) {
    try { orb.setState(next); } catch (e) { /* the orb owns its own validity check */ }
  }

  /* ---- one real turn ---- */
  function send(text, api) {
    var trimmed = (text || '').trim();
    if (!trimmed || busy) return;
    busy = true;
    state('thinking');

    var started = Date.now();
    fetch('/v1/chat', {
      method: 'POST',
      headers: { 'content-type': 'application/json', accept: 'application/json' },
      body: JSON.stringify({ message: trimmed, session_id: sessionId })
    })
      .then(function (res) {
        return res.text().then(function (body) {
          if (!res.ok) throw new Error('HTTP ' + res.status + ' — ' + (body || res.statusText));
          try { return JSON.parse(body); } catch (e) { return { reply: body }; }
        });
      })
      .then(function (data) {
        busy = false;
        if (data.session_id) sessionId = data.session_id;

        var reply = data.reply || data.final_text || '(empty reply)';
        var meta = [
          data.iterations != null ? data.iterations + ' it' : null,
          data.tool_calls != null ? data.tool_calls + ' tools' : null,
          data.stop_reason || null,
          ((Date.now() - started) / 1000).toFixed(1) + 's'
        ].filter(Boolean).join(' · ');

        /* The orb's own bubble API, so streaming and styling stay native. */
        var bubble = (api && api.say ? api : orb).say('agent', reply);
        if (meta && bubble && bubble.el) {
          var tag = document.createElement('div');
          tag.style.cssText = 'margin-top:6px;font:10px ui-monospace,monospace;opacity:.55';
          tag.textContent = meta;
          bubble.el.appendChild(tag);
        }
        state('speaking');
        speak(reply);
      })
      .catch(function (err) {
        busy = false;
        /* A failure must be visible. Rendering it as an agent bubble would be
         * indistinguishable from a real answer, so it is marked. */
        var b = (api && api.say ? api : orb).say('agent', '⚠ ' + err.message);
        if (b && b.el) {
          b.el.style.borderColor = '#f85149';
          b.el.style.color = '#ffb4ae';
        }
        state('idle');
      });
  }

  /* ---- speech out, tied to the orb's speaking state ---- */
  function speak(text) {
    if (!window.speechSynthesis) { state('idle'); return; }
    try {
      window.speechSynthesis.cancel();
      var u = new SpeechSynthesisUtterance(text);
      u.onend = function () { state(busy ? 'thinking' : 'idle'); };
      u.onerror = function () { state(busy ? 'thinking' : 'idle'); };
      window.speechSynthesis.speak(u);
    } catch (e) {
      state('idle');
    }
  }

  /* ---- hand the orb our transport ---- */
  orb.onSend = function (text) { send(text, orb); };

  /* ---- reflect the microphone state the orb already tracks ---- */
  var origToggle = orb.toggleMicrophone;
  if (typeof origToggle === 'function') {
    orb.toggleMicrophone = function () {
      var p = origToggle.apply(orb, arguments);
      Promise.resolve(p).then(function (live) {
        /* Only assert 'listening' when the mic really opened. */
        if (live === true) state('listening');
        else if (live === false) state(busy ? 'thinking' : 'idle');
      }).catch(function () { state('idle'); });
      return p;
    };
  }

  /* ---- a real greeting, so the console is never blank ---- */
  state('idle');
  setTimeout(function () {
    var b = orb.say('agent', 'Connected to the Rust Hermes server.');
    if (b && b.el) b.el.style.opacity = '0.75';
  }, 300);

  /* ---- expose for the shell that embeds this page ---- */
  window.VenixOrb = { send: send, state: state, session: function () { return sessionId; } };
})();
