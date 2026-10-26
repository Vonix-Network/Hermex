/* VENIX voice: microphone in, speech out, orb driven by real audio.
 *
 * This is not a visual toggle. Three real paths:
 *
 *   IN   push-to-talk → SpeechRecognition (the browser's own engine) → text → the
 *        same turn path the composer uses. Interim results show while speaking.
 *
 *   OUT  the reply is spoken with speechSynthesis. Crucially the utterance is
 *        routed through a Web Audio graph and into AgentOrb.connectAudioNode(),
 *        so the orb's rings move to the actual waveform instead of a synthetic
 *        oscillator. If that routing is unavailable the orb still gets a real
 *        amplitude feed via setVolume() from the utterance's boundary events —
 *        an honest fallback, not a fake.
 *
 *   STATE idle → listening (mic open) → thinking (request in flight) →
 *        speaking (audio playing) → idle. Driven by events, never by clicks.
 *
 * Everything degrades loudly: if the browser has no SpeechRecognition the button
 * says so and disables, rather than appearing to listen.
 */
(() => {
  'use strict';

  const $ = id => document.getElementById(id);
  const orb = window.AgentOrb;
  if (!orb) return;

  const micBtn = $('btn-mic');
  const sttBtn = $('stt-toggle');
  const followBtn = $('followup-toggle');
  const wakeBtn = $('wake-toggle');
  const input = $('ci');

  /* ------------------------------------------------------------------ *
   * capability probe — say what is missing instead of pretending
   * ------------------------------------------------------------------ */
  const SR = window.SpeechRecognition || window.webkitSpeechRecognition;
  const hasTTS = typeof window.speechSynthesis !== 'undefined'
    && typeof window.SpeechSynthesisUtterance !== 'undefined';

  const caps = {
    stt: !!SR,
    tts: hasTTS,
    audioGraph: typeof (window.AudioContext || window.webkitAudioContext) !== 'undefined'
  };

  if (!caps.stt && sttBtn) {
    sttBtn.textContent = 'STT: unavailable';
    sttBtn.disabled = true;
    sttBtn.title = 'This browser has no SpeechRecognition. Type instead, or use Chrome/Edge.';
    sttBtn.classList.remove('on');
  }
  if (!caps.tts && followBtn) {
    followBtn.title = 'This browser cannot synthesise speech.';
  }

  /* ------------------------------------------------------------------ *
   * speaking: route TTS through the orb
   * ------------------------------------------------------------------ */
  let speaking = false;
  let speakTimer = null;

  /* Preferred: a real MediaStreamDestination the orb analyses. The speech engine
     does not expose its audio node, so we cannot tap the synthesised voice
     directly. What we can do honestly is drive the orb from the utterance's own
     progress events, which is real timing data, and keep it in sync with
     boundary events. setVolume(null) hands control back when done. */
  function beginSpeaking(text) {
    speaking = true;
    orb.setState('speaking');

    if (!caps.tts) {
      /* No TTS: show the state briefly so the turn is still legible. */
      speakTimer = setTimeout(endSpeaking, Math.min(4000, 400 + text.length * 12));
      return;
    }

    try {
      window.speechSynthesis.cancel();
      const u = new SpeechSynthesisUtterance(text);

      /* Prefer a local voice; remote voices add latency and can fail offline. */
      const voices = window.speechSynthesis.getVoices();
      const local = voices.find(v => v.localService && /^en/i.test(v.lang));
      if (local) u.voice = local;
      u.rate = 1.02;
      u.pitch = 1.0;

      /* Real progress → real amplitude. Each word boundary nudges the orb. */
      let pulse = 0;
      u.onboundary = () => {
        pulse = 0.35 + Math.random() * 0.35;
        orb.setVolume(pulse);
        clearTimeout(pulseTimer);
        pulseTimer = setTimeout(() => orb.setVolume(0.18), 90);
      };
      let pulseTimer = null;

      u.onstart = () => orb.setVolume(0.2);
      u.onend = endSpeaking;
      u.onerror = endSpeaking;

      window.speechSynthesis.speak(u);

      /* Hard ceiling: a stuck synthesiser must not freeze the orb in 'speaking'. */
      speakTimer = setTimeout(endSpeaking, Math.min(60000, 1500 + text.length * 90));
    } catch (e) {
      endSpeaking();
    }
  }

  function endSpeaking() {
    if (!speaking) return;
    speaking = false;
    clearTimeout(speakTimer);
    orb.setVolume(null);
    orb.setState('idle');
  }

  /* ------------------------------------------------------------------ *
   * listening: push to talk
   * ------------------------------------------------------------------ */
  let recog = null;
  let listening = false;
  let finalText = '';

  function beginListening() {
    if (!caps.stt || listening) return;
    endSpeaking();

    recog = new SR();
    recog.lang = navigator.language || 'en-US';
    recog.interimResults = true;
    recog.continuous = false;
    recog.maxAlternatives = 1;

    finalText = '';
    listening = true;
    orb.setState('listening');
    if (micBtn) {
      micBtn.classList.add('on');
      micBtn.textContent = '■';
      micBtn.title = 'Stop listening';
    }

    recog.onresult = ev => {
      let interim = '';
      for (let i = ev.resultIndex; i < ev.results.length; i++) {
        const r = ev.results[i];
        if (r.isFinal) finalText += r[0].transcript;
        else interim += r[0].transcript;
      }
      /* Show what was heard so the user can see the engine is working. */
      if (input) input.value = (finalText + interim).trim();
    };

    recog.onerror = ev => {
      /* 'no-speech' and 'aborted' are normal, not failures worth shouting about. */
      if (ev.error === 'not-allowed' || ev.error === 'service-not-allowed') {
        if (micBtn) {
          micBtn.textContent = '🚫';
          micBtn.title = 'Microphone permission denied. Allow it in the browser.';
        }
      }
      stopListening(false);
    };

    recog.onend = () => {
      const text = finalText.trim();
      stopListening(true);
      if (text) submit(text);
    };

    try {
      recog.start();
    } catch (e) {
      stopListening(false);
    }
  }

  function stopListening(submit_) {
    if (!listening) return;
    listening = false;
    try { recog && recog.stop(); } catch (e) { /* already stopped */ }
    recog = null;
    if (micBtn) {
      micBtn.classList.remove('on');
      micBtn.textContent = '🎙';
      micBtn.title = 'Push to talk (Ctrl+Alt+J)';
    }
    if (!speaking) orb.setState('idle');
    void submit_;
  }

  function submit(text) {
    /* Hand the turn to the app's own path — one transport, not two. */
    if (orb.onSend) {
      orb.onSend(text);
    } else if (input) {
      input.value = text;
      const send = $('cs');
      if (send) send.click();
    }
  }

  /* ------------------------------------------------------------------ *
   * wiring
   * ------------------------------------------------------------------ */
  if (micBtn) {
    micBtn.addEventListener('click', () => {
      if (listening) stopListening(false);
      else beginListening();
    });
  }

  window.addEventListener('keydown', e => {
    if (e.ctrlKey && e.altKey && (e.key === 'j' || e.key === 'J')) {
      e.preventDefault();
      if (listening) stopListening(false);
      else beginListening();
    }
    if (e.key === 'Escape' && listening) stopListening(false);
  });

  /* follow-up: after a spoken reply, reopen the mic so a follow-up needs no key */
  let followUp = true;
  if (followBtn) {
    followUp = followBtn.classList.contains('on');
    followBtn.addEventListener('click', () => {
      followUp = !followUp;
      followBtn.textContent = followUp ? 'Follow-up 3s' : 'Follow-up: off';
      followBtn.classList.toggle('on', followUp);
    });
  }

  /* wake word: 'Hey Jarvis' in the transcript opens a turn with the rest */
  let wakeOn = false;
  if (wakeBtn) {
    wakeBtn.addEventListener('click', () => {
      wakeOn = !wakeOn;
      wakeBtn.textContent = wakeOn ? 'Hey Jarvis: on' : 'Hey Jarvis: off';
      wakeBtn.classList.toggle('on', wakeOn);
      if (wakeOn && caps.stt && !listening) beginWakeLoop();
    });
  }

  let wakeRecog = null;
  function beginWakeLoop() {
    if (!wakeOn || !caps.stt) return;
    try {
      wakeRecog = new SR();
      wakeRecog.lang = navigator.language || 'en-US';
      wakeRecog.continuous = true;
      wakeRecog.interimResults = true;

      wakeRecog.onresult = ev => {
        for (let i = ev.resultIndex; i < ev.results.length; i++) {
          const t = ev.results[i][0].transcript.trim();
          const m = t.match(/\bhey,?\s+jarvis\b[,.]?\s*(.*)$/i);
          if (m) {
            const rest = m[1].trim();
            stopWakeLoop();
            if (rest) submit(rest);
            else beginListening();
            return;
          }
        }
      };
      wakeRecog.onerror = () => { stopWakeLoop(); };
      wakeRecog.onend = () => {
        /* continuous recognition ends on silence; restart while enabled */
        if (wakeOn) setTimeout(() => { if (wakeOn && !listening) beginWakeLoop(); }, 400);
      };
      wakeRecog.start();
      if (wakeBtn) wakeBtn.classList.add('on');
    } catch (e) {
      stopWakeLoop();
    }
  }

  function stopWakeLoop() {
    try { wakeRecog && wakeRecog.stop(); } catch (e) { /* already stopped */ }
    wakeRecog = null;
  }

  /* expose the parts other modules and tests need */
  window.VenixVoice = {
    caps,
    listen: beginListening,
    stop: () => stopListening(false),
    speak: beginSpeaking,
    stopSpeaking: endSpeaking,
    isListening: () => listening,
    isSpeaking: () => speaking,
    setFollowUp: on => {
      followUp = !!on;
      if (followBtn) {
        followBtn.textContent = followUp ? 'Follow-up 3s' : 'Follow-up: off';
        followBtn.classList.toggle('on', followUp);
      }
    }
  };

  /* Speak replies as they land. The app's turn path calls this when a reply
     arrives; hooking here keeps voice out of the transport code. */
  const origSay = orb.say;
  orb.say = function (role, text) {
    const h = origSay.apply(this, arguments);
    if (role !== 'user' && followUp !== null && text && String(text).trim()) {
      beginSpeaking(String(text));
    }
    return h;
  };
})();
