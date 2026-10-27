/* Zion panels — Chat transcript, Vision, Voice, Settings, Diagnostics.
 *
 * The Chat panel is the one place that mutates conversation state, so it owns the
 * turn lifecycle: `busy` is set before the request and cleared after, and the orb
 * state is derived from that same flag rather than from a click.
 *
 * Vision and Voice report capability, not aspiration. The server has no upload or
 * speech endpoint, so Vision renders an explicit unavailable state; Voice reports
 * the browser's own API support and never claims a transcription happened.
 */
(function () {
  'use strict';

  var Ui = window.ZionUi;
  var Api = window.ZionApi;
  var Console = window.ZionConsole;
  if (!Ui || !Api || !Console) return;

  var state = Api.state;

  /* ================================================================== *
   * Chat transcript
   * ================================================================== */

  var transcript = [];

  Console.register({
    id: 'chat',
    label: 'Transcript',
    hint: 'This session’s messages and the tool calls behind them',
    watch: ['session', 'turn'],
    render: function (host) {
      drawChat(host);
    }
  });

  /** Called by the chat lane when a turn lands. */
  function pushTurn(entry) {
    transcript.push(entry);
    if (transcript.length > 200) transcript.shift();
    var current = Console.current();
    if (current && current.id === 'chat') Console.refresh();
  }

  function drawChat(host) {
    Ui.clear(host);

    var session = state.sessionId ? Api.sessionById(state.sessionId) : null;
    var head = Ui.section('Session', session
      ? session.name
      : 'No session selected. Sending a message starts one.');
    if (session) {
      head.appendChild(Ui.row('Id', session.id));
      head.appendChild(Ui.row('Turns', String(session.turns)));
      head.appendChild(Ui.row('Tokens', Ui.tokens(session.input_tokens) + ' in · ' +
        Ui.tokens(session.output_tokens) + ' out'));
      if (session.last) {
        head.appendChild(Ui.row('Last stop', session.last.stop_reason,
          { state: session.last.error ? 'bad' : 'ok' }));
        if (session.last.error) {
          head.appendChild(Ui.row('Last error', session.last.error,
            { state: 'bad', mono: false }));
        }
      }
    }
    host.appendChild(head);

    var list = Ui.el('div', 'transcript');
    if (!transcript.length) {
      Ui.empty(list, 'Nothing in this transcript yet',
        'Messages you send from the composer appear here with their token and tool detail.');
    } else {
      for (var i = 0; i < transcript.length; i++) {
        list.appendChild(turnCard(transcript[i]));
      }
    }
    host.appendChild(list);
  }

  function turnCard(entry) {
    var card = Ui.el('article', 'turn-card' + (entry.error ? ' failed' : ''));
    var head = Ui.el('div', 'turn-head');
    head.appendChild(Ui.el('span', 'turn-role', entry.role || 'agent'));
    head.appendChild(Ui.el('span', 'spacer'));
    head.appendChild(Ui.el('span', 'turn-time', Ui.clock(entry.at_s)));
    card.appendChild(head);

    card.appendChild(Ui.el('div', 'turn-body', entry.text || ''));

    if (entry.meta) {
      var meta = Ui.el('div', 'turn-meta');
      meta.appendChild(Ui.el('span', null, entry.meta.stop_reason || 'unknown'));
      meta.appendChild(Ui.el('span', null, String(entry.meta.iterations || 0) + ' iterations'));
      meta.appendChild(Ui.el('span', null, String(entry.meta.tool_calls || 0) + ' tool calls'));
      meta.appendChild(Ui.el('span', null, Ui.tokens(entry.meta.input_tokens) + '→' +
        Ui.tokens(entry.meta.output_tokens) + ' tok'));
      card.appendChild(meta);
    }

    if (entry.events && entry.events.length) {
      var events = Ui.el('div', 'turn-events');
      for (var i = 0; i < entry.events.length; i++) {
        var event = entry.events[i];
        var row = Ui.el('div', 'turn-event ' + event.status);
        row.appendChild(Ui.el('span', 'event-name', event.name));
        row.appendChild(Ui.el('span', 'event-status', event.status));
        row.appendChild(Ui.el('span', 'event-args', event.arguments_preview));
        if (event.result_preview) {
          row.appendChild(Ui.el('span', 'event-result', event.result_preview));
        }
        events.appendChild(row);
      }
      card.appendChild(events);
    }
    return card;
  }

  /* ================================================================== *
   * Vision
   * ================================================================== */

  Console.register({
    id: 'vision',
    label: 'Vision',
    hint: 'Browser capability and the server’s upload lane',
    watch: [],
    render: function (host) {
      Ui.loading(host, 'Reading vision capability');
      Api.api.vision().then(function (result) {
        if (!result.ok) {
          Ui.error(host, 'Vision capability unavailable', result,
            function () { Console.refresh(); });
          return;
        }
        drawVision(host, result.value);
      });
    }
  });

  function drawVision(host, data) {
    Ui.clear(host);

    var server = Ui.section('Server',
      'What the server can accept. Nothing here is inferred from the browser.');
    server.appendChild(Ui.row('State', data.state,
      { state: data.state === 'ok' ? 'ok' : 'bad' }));
    server.appendChild(Ui.row('Reason', data.reason, { mono: false }));
    server.appendChild(Ui.row('Upload endpoint', data.upload_endpoint || null,
      { state: data.upload_endpoint ? 'ok' : 'bad' }));
    server.appendChild(Ui.row('Upload limit',
      data.max_upload_bytes == null ? null : Ui.bytes(data.max_upload_bytes),
      { state: data.max_upload_bytes == null ? 'bad' : 'ok' }));
    host.appendChild(server);

    /* Browser probe: a real check, run here and reported as-is. */
    var browser = Ui.section('Browser',
      'Probed now. This says whether the device can capture, not whether analysis exists.');
    var hasMedia = !!(navigator.mediaDevices && navigator.mediaDevices.getUserMedia);
    var hasShare = !!(navigator.mediaDevices && navigator.mediaDevices.getDisplayMedia);
    var hasCapture = !!(window.ImageCapture);
    browser.appendChild(Ui.row('getUserMedia', hasMedia ? 'available' : 'missing',
      { state: hasMedia ? 'ok' : 'bad' }));
    browser.appendChild(Ui.row('getDisplayMedia', hasShare ? 'available' : 'missing',
      { state: hasShare ? 'ok' : 'warn' }));
    browser.appendChild(Ui.row('ImageCapture', hasCapture ? 'available' : 'missing',
      { state: hasCapture ? 'ok' : 'warn' }));
    browser.appendChild(Ui.row('Camera permission',
      'not requested — asking for a device the server cannot use would be noise',
      { state: 'warn', mono: false }));
    host.appendChild(browser);

    if (data.client_requirements && data.client_requirements.length) {
      var requirements = Ui.section('What a capture path would need');
      for (var i = 0; i < data.client_requirements.length; i++) {
        requirements.appendChild(Ui.row('requirement', data.client_requirements[i],
          { mono: false }));
      }
      host.appendChild(requirements);
    }
  }

  /* ================================================================== *
   * Voice
   * ================================================================== */

  Console.register({
    id: 'voice',
    label: 'Voice',
    hint: 'Browser speech capability, lifecycle, and degradation',
    watch: ['busy'],
    render: function (host) {
      drawVoice(host);
    }
  });

  function drawVoice(host) {
    Ui.clear(host);

    var caps = (window.ZionVoice && window.ZionVoice.caps) || {};
    var SR = window.SpeechRecognition || window.webkitSpeechRecognition;
    var hasTts = typeof window.speechSynthesis !== 'undefined' &&
      typeof window.SpeechSynthesisUtterance !== 'undefined';

    var capability = Ui.section('Capability',
      'Probed in this browser. The server has no speech endpoint, so recognition and ' +
      'synthesis happen locally.');
    capability.appendChild(Ui.row('Speech recognition', SR ? 'available' : 'unavailable',
      { state: SR ? 'ok' : 'bad' }));
    capability.appendChild(Ui.row('Speech synthesis', hasTts ? 'available' : 'unavailable',
      { state: hasTts ? 'ok' : 'bad' }));
    capability.appendChild(Ui.row('Audio graph',
      (window.AudioContext || window.webkitAudioContext) ? 'available' : 'unavailable',
      { state: (window.AudioContext || window.webkitAudioContext) ? 'ok' : 'bad' }));
    capability.appendChild(Ui.row('Server speech endpoint', null,
      { state: 'bad', title: 'No route exists; STT and TTS run in the browser' }));
    host.appendChild(capability);

    var lifecycle = Ui.section('Lifecycle',
      'The orb state comes from these events. No control here sets it directly.');
    var current = (window.AgentOrb && window.AgentOrb.getStatus)
      ? window.AgentOrb.getStatus()
      : null;
    lifecycle.appendChild(Ui.row('Orb state', current ? current.state : 'unknown'));
    lifecycle.appendChild(Ui.row('Listening',
      window.ZionVoice && window.ZionVoice.isListening
        ? (window.ZionVoice.isListening() ? 'yes' : 'no')
        : 'unavailable'));
    lifecycle.appendChild(Ui.row('Speaking',
      window.ZionVoice && window.ZionVoice.isSpeaking
        ? (window.ZionVoice.isSpeaking() ? 'yes' : 'no')
        : 'unavailable'));
    lifecycle.appendChild(Ui.row('Turn in flight', state.busy ? 'yes' : 'no'));
    host.appendChild(lifecycle);

    if (!SR) {
      var degraded = Ui.section('Degradation');
      degraded.appendChild(Ui.el('div', 'state error',
        'This browser has no SpeechRecognition. The microphone button is disabled and ' +
        'says so; typing still works. Chrome or Edge provides it.'));
      host.appendChild(degraded);
    }

    var notes = Ui.section('Behaviour');
    notes.appendChild(Ui.row('Wake word',
      'Hey Zion is matched in the local transcript; it opens a turn with the remainder.',
      { mono: false }));
    notes.appendChild(Ui.row('Interruption',
      'Speaking stops when a new recording starts; the reply text stays in the transcript.',
      { mono: false }));
    notes.appendChild(Ui.row('Follow-up',
      'After a spoken reply the microphone reopens for a short window when follow-up is on.',
      { mono: false }));
    host.appendChild(notes);
  }

  /* ================================================================== *
   * Settings
   * ================================================================== */

  Console.register({
    id: 'settings',
    label: 'Settings',
    hint: 'Ten groups, each read from live state',
    watch: ['sessions'],
    render: function (host) {
      Ui.loading(host, 'Reading configuration');
      Promise.all([Api.api.config(), Api.api.models(), Api.api.tools(),
        Api.api.approvals(), Api.api.harness()]).then(function (results) {
        if (!results[0].ok) {
          Ui.error(host, 'Configuration unavailable', results[0],
            function () { Console.refresh(); });
          return;
        }
        drawSettings(host, results);
      });
    }
  });

  function drawSettings(host, results) {
    var config = results[0].value;
    var models = results[1];
    var tools = results[2];
    var approvals = results[3];
    var harness = results[4];
    Ui.clear(host);

    var nav = Ui.section('Groups',
      'Each group is a lane the server reports on. A group in red is a lane this build ' +
      'cannot serve, not a rendering gap.');
    var chips = Ui.el('div', 'chip-row');
    for (var i = 0; i < config.sections.length; i++) {
      var section = config.sections[i];
      var chip = Ui.el('span', 'section-chip ' + section.state);
      chip.appendChild(Ui.el('span', 'section-title', section.title));
      chip.appendChild(Ui.el('span', 'section-state', section.state));
      chip.title = section.detail;
      chips.appendChild(chip);
    }
    nav.appendChild(chips);
    host.appendChild(nav);

    /* --- provider --- */
    var provider = Ui.section('Provider and model',
      'The credential is reported by name and presence. The value never leaves the server.');
    provider.appendChild(Ui.row('Model', config.model));
    provider.appendChild(Ui.row('Endpoint', config.base_url));
    provider.appendChild(Ui.row('Credential variable', config.api_key_env));
    provider.appendChild(Ui.row('Credential present',
      config.api_key_present ? 'yes' : 'NO — every turn will fail',
      { state: config.api_key_present ? 'ok' : 'bad' }));
    if (models.ok) {
      provider.appendChild(Ui.row('Route', models.value.route));
      provider.appendChild(Ui.row('Selectable models', models.value.available.join(', ')));
      provider.appendChild(Ui.row('Why only one', models.value.note, { mono: false }));
    } else {
      provider.appendChild(Ui.el('div', 'state error',
        'Models unavailable — ' + models.message));
    }
    host.appendChild(provider);

    /* --- runtime --- */
    var runtime = Ui.section('Runtime and session');
    runtime.appendChild(Ui.row('Profile', config.profile));
    runtime.appendChild(Ui.row('Auth mode', config.auth_mode));
    runtime.appendChild(Ui.row('Bind', config.bind));
    runtime.appendChild(Ui.row('Iterations per turn', String(config.max_iterations)));
    runtime.appendChild(Ui.row('Tool calls per turn', String(config.max_tool_calls)));
    host.appendChild(runtime);

    /* --- tools --- */
    var toolGroup = Ui.section('Tools', tools.ok ? tools.value.write_policy : 'unavailable');
    if (tools.ok) {
      toolGroup.appendChild(Ui.row('Registered', String(tools.value.count)));
      var table = Ui.el('div', 'settings-tool-table');
      for (var t = 0; t < tools.value.tools.length; t++) {
        var tool = tools.value.tools[t];
        var row = Ui.el('div', 'settings-tool-row');
        row.appendChild(Ui.el('span', 'tool-name', tool.name));
        row.appendChild(Ui.el('span', 'tool-effect', tool.effect));
        row.appendChild(Ui.el('span', 'tool-enabled',
          tool.enabled ? 'enabled' : 'disabled'));
        table.appendChild(row);
      }
      toolGroup.appendChild(table);
    } else {
      toolGroup.appendChild(Ui.el('div', 'state error', tools.message));
    }
    host.appendChild(toolGroup);

    /* --- approvals --- */
    var approvalGroup = Ui.section('Approvals and security');
    if (approvals.ok) {
      approvalGroup.appendChild(Ui.row('Pending', String(approvals.value.pending_count),
        { state: approvals.value.pending_count ? 'warn' : 'ok' }));
      approvalGroup.appendChild(Ui.row('Deny globs',
        approvals.value.deny_patterns.length
          ? approvals.value.deny_patterns.join(', ')
          : 'none configured',
        { state: approvals.value.deny_patterns.length ? 'ok' : 'warn' }));
      approvalGroup.appendChild(Ui.row('Request lifetime',
        approvals.value.effect_ttl_s + ' s'));
      approvalGroup.appendChild(Ui.row('Payload limit',
        Ui.bytes(approvals.value.max_effect_bytes)));
    } else {
      approvalGroup.appendChild(Ui.el('div', 'state error', approvals.message));
    }
    host.appendChild(approvalGroup);

    /* --- workspace --- */
    var workspace = Ui.section('Workspace');
    workspace.appendChild(Ui.row('Root', config.workspace));
    workspace.appendChild(Ui.row('Root readable', config.workspace_exists ? 'yes' : 'NO',
      { state: config.workspace_exists ? 'ok' : 'bad' }));
    workspace.appendChild(Ui.row('Writes', config.write_allowed ? 'enabled' : 'disabled',
      { state: config.write_allowed ? 'warn' : 'ok' }));
    workspace.appendChild(Ui.row('Graph index', config.graph_enabled ? 'on' : 'off',
      { state: config.graph_enabled ? 'ok' : 'warn' }));
    workspace.appendChild(Ui.row('Harness library',
      config.harness_library_enabled ? 'on' : 'off',
      { state: config.harness_library_enabled ? 'ok' : 'warn' }));
    host.appendChild(workspace);

    /* --- voice --- */
    var voice = Ui.section('Voice',
      'Client-side only. The server holds no speech settings, so there is nothing to save here.');
    voice.appendChild(Ui.row('Recognition engine',
      (window.SpeechRecognition || window.webkitSpeechRecognition) ? 'browser' : 'unavailable',
      { state: (window.SpeechRecognition || window.webkitSpeechRecognition) ? 'ok' : 'bad' }));
    voice.appendChild(Ui.row('Synthesis',
      typeof window.speechSynthesis !== 'undefined' ? 'browser' : 'unavailable',
      { state: typeof window.speechSynthesis !== 'undefined' ? 'ok' : 'bad' }));
    host.appendChild(voice);

    /* --- appearance --- */
    var appearance = Ui.section('Appearance and orb',
      'The variant is stored in this browser and applies immediately.');
    var grid = Ui.el('div', 'orb-grid');
    var names = [
      'ZION golden core', 'Ultron crimson matrix', 'Arc reactor', 'Quantum swarm',
      'Holo gyroscope', 'Ferrofluid symbiote', 'Geodesic wireframe', 'Plasma nebula',
      'Synaptic lattice', 'Acoustic harmonics', 'DNA helix', 'Sonar radar',
      'Atomic orbitals', 'Hex shield dome', 'Iris eye', 'Singularity',
      'Radial spectrum', 'Crystal icosahedron', 'Harmonograph', 'Liquid core'
    ];
    var current = 4;
    try { current = +localStorage.getItem('zion_orb') || 4; } catch (e) { current = 4; }
    for (var n = 0; n < names.length; n++) {
      (function (index) {
        var variant = index + 1;
        var button = Ui.el('button', 'orb-choice' + (variant === current ? ' on' : ''));
        button.type = 'button';
        button.appendChild(Ui.el('span', 'orb-index',
          String(variant).padStart(2, '0')));
        button.appendChild(Ui.el('span', 'orb-name', names[index]));
        button.addEventListener('click', function () {
          if (window.AgentOrb) window.AgentOrb.setVariant(variant);
          try { localStorage.setItem('zion_orb', String(variant)); } catch (e) { /* private */ }
          var all = grid.querySelectorAll('.orb-choice');
          for (var i = 0; i < all.length; i++) all[i].classList.remove('on');
          button.classList.add('on');
        });
        grid.appendChild(button);
      })(n);
    }
    appearance.appendChild(grid);
    host.appendChild(appearance);

    /* --- missions --- */
    var missions = Ui.section('Missions and harnessing');
    if (harness.ok) {
      missions.appendChild(Ui.row('Surface', harness.value.surface));
      missions.appendChild(Ui.row('Always-on cap', harness.value.always_on_max + ' chars'));
      missions.appendChild(Ui.row('Library', harness.value.library.state,
        { state: harness.value.library.state === 'ok' ? 'ok' : 'warn' }));
      missions.appendChild(Ui.row('Library detail', harness.value.library.reason,
        { mono: false }));
    } else {
      missions.appendChild(Ui.el('div', 'state error', harness.message));
    }
    host.appendChild(missions);

    /* --- privacy --- */
    var privacy = Ui.section('Privacy and audit',
      'Credential shapes are masked before a value reaches a log, an audit row, or a ' +
      'tool preview. Redaction happens at the boundary, not at render time.');
    privacy.appendChild(Ui.row('Audit ring', 'append-only, bounded'));
    privacy.appendChild(Ui.row('Dropped entries', 'reported, never hidden',
      { mono: false }));
    host.appendChild(privacy);

    /* --- diagnostics shortcut --- */
    var advanced = Ui.section('Advanced diagnostics');
    advanced.appendChild(Ui.row('Open the diagnostics pane for build identity, feature ' +
      'flags, limits and recent events.', null, { mono: false }));
    advanced.appendChild(Ui.button('Open diagnostics', function () {
      Console.open('diagnostics');
    }, { variant: 'small' }));
    host.appendChild(advanced);
  }

  /* ================================================================== *
   * Diagnostics
   * ================================================================== */

  Console.register({
    id: 'diagnostics',
    label: 'Diagnostics',
    hint: 'Build identity, feature flags, limits, recent events',
    watch: [],
    render: function (host) {
      Ui.loading(host, 'Reading diagnostics');
      Api.api.diagnostics().then(function (result) {
        if (!result.ok) {
          Ui.error(host, 'Diagnostics unavailable', result, function () { Console.refresh(); });
          return;
        }
        drawDiagnostics(host, result.value);
      });
    }
  });

  function drawDiagnostics(host, data) {
    Ui.clear(host);

    var build = Ui.section('Build');
    build.appendChild(Ui.row('Service', data.build.service));
    build.appendChild(Ui.row('Version', data.build.version));
    build.appendChild(Ui.row('Profile', data.build.profile));
    build.appendChild(Ui.row('Target', data.build.target));
    build.appendChild(Ui.row('Commit', data.build.commit || null,
      { state: data.build.commit ? 'ok' : 'warn' }));
    build.appendChild(Ui.row('Debug assertions', data.build.debug_assertions ? 'on' : 'off',
      { state: data.build.debug_assertions ? 'warn' : 'ok' }));
    build.appendChild(Ui.row('Auth mode', data.auth_mode));
    host.appendChild(build);

    var runtime = Ui.section('Runtime');
    runtime.appendChild(Ui.row('Uptime', Ui.duration(data.runtime.uptime_s * 1000)));
    runtime.appendChild(Ui.row('Requests served', String(data.runtime.requests_served)));
    runtime.appendChild(Ui.row('Turns completed', String(data.runtime.turns_completed)));
    runtime.appendChild(Ui.row('Turns failed', String(data.runtime.turns_failed),
      { state: data.runtime.turns_failed ? 'bad' : 'ok' }));
    runtime.appendChild(Ui.row('Process id', String(data.runtime.pid)));
    host.appendChild(runtime);

    var config = Ui.section('Configuration');
    config.appendChild(Ui.row('Valid', data.config_valid ? 'yes' : 'NO',
      { state: data.config_valid ? 'ok' : 'bad' }));
    for (var i = 0; i < data.config_errors.length; i++) {
      config.appendChild(Ui.row('error', data.config_errors[i], { state: 'bad', mono: false }));
    }
    config.appendChild(Ui.row('Credential variable', data.credential_env));
    config.appendChild(Ui.row('Credential present', data.credential_present ? 'yes' : 'NO',
      { state: data.credential_present ? 'ok' : 'bad' }));
    config.appendChild(Ui.row('Workspace', data.workspace));
    config.appendChild(Ui.row('Workspace readable', data.workspace_readable ? 'yes' : 'NO',
      { state: data.workspace_readable ? 'ok' : 'bad' }));
    config.appendChild(Ui.row('Graph root', data.graph_root || null,
      { state: data.graph_root ? 'ok' : 'warn' }));
    config.appendChild(Ui.row('Harness root', data.harness_root || null,
      { state: data.harness_root ? 'ok' : 'warn' }));
    host.appendChild(config);

    var features = Ui.section('Feature flags',
      'Off is not a failure; it is a lane this process did not start with.');
    var table = Ui.el('div', 'feature-table');
    for (var j = 0; j < data.features.length; j++) {
      var feature = data.features[j];
      var row = Ui.el('div', 'feature-row ' + feature.state);
      row.appendChild(Ui.el('span', 'feature-name', feature.name));
      row.appendChild(Ui.el('span', 'feature-state', feature.state));
      row.appendChild(Ui.el('span', 'feature-detail', feature.detail));
      table.appendChild(row);
    }
    features.appendChild(table);
    host.appendChild(features);

    var limits = Ui.section('Limits');
    var limitTable = Ui.el('div', 'limit-table');
    for (var k = 0; k < data.limits.length; k++) {
      var limit = data.limits[k];
      var line = Ui.el('div', 'limit-row');
      line.appendChild(Ui.el('span', 'limit-name', limit.name));
      line.appendChild(Ui.el('span', 'limit-value', String(limit.value)));
      line.appendChild(Ui.el('span', 'limit-unit', limit.unit));
      line.appendChild(Ui.el('span', 'limit-detail', limit.detail));
      limitTable.appendChild(line);
    }
    limits.appendChild(limitTable);
    host.appendChild(limits);

    var events = Ui.section('Recent events',
      'Newest last. Details are redacted and clipped before they are stored.');
    if (!data.events.length) {
      events.appendChild(Ui.el('div', 'state empty', 'No events recorded yet.'));
    } else {
      var log = Ui.el('div', 'event-log');
      for (var m = 0; m < data.events.length; m++) {
        var event = data.events[m];
        var line2 = Ui.el('div', 'event-line');
        line2.appendChild(Ui.el('span', 'event-seq', '#' + event.seq));
        line2.appendChild(Ui.el('span', 'event-time', Ui.clock(event.at_s)));
        line2.appendChild(Ui.el('span', 'event-kind', event.kind));
        line2.appendChild(Ui.el('span', 'event-detail', event.detail));
        log.appendChild(line2);
      }
      events.appendChild(log);
    }
    host.appendChild(events);
  }

  window.ZionChatPanel = {
    pushTurn: pushTurn,
    reset: function () { transcript = []; }
  };
})();
