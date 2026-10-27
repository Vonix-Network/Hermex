/* Zion panels — Overview, Sessions, Tools, Approvals.
 *
 * Each panel renders exactly what its endpoint returned. Where the server says
 * "unavailable" or reports an `unavailable` entry, the panel renders a red row
 * with the server's own reason rather than hiding the field. Nothing here invents
 * a value: a null renders as a gap, and a gap is labelled.
 */
(function () {
  'use strict';

  var Ui = window.ZionUi;
  var Api = window.ZionApi;
  var Console = window.ZionConsole;
  if (!Ui || !Api || !Console) {
    console.error('[zion] panels need zion-ui, zion-api and zion-console');
    return;
  }

  var state = Api.state;

  /* ================================================================== *
   * Overview
   * ================================================================== */

  Console.register({
    id: 'overview',
    label: 'Overview',
    hint: 'Live run status: route, session, turn telemetry, limits',
    watch: ['sessions', 'turn', 'busy'],
    render: function (host, ctx) {
      Ui.loading(host, 'Reading live status');
      Api.api.overview().then(function (result) {
        if (!result.ok) {
          Ui.error(host, 'Live status unavailable', result, function () { Console.refresh(); });
          return;
        }
        drawOverview(host, result.value);
      });
    }
  });

  function drawOverview(host, data) {
    Ui.clear(host);

    /* --- route --- */
    var route = Ui.section('Route', 'Read from the configuration this process started with.');
    var keyState = data.route.api_key_present ? 'ok' : 'bad';
    route.appendChild(Ui.row('Model', data.route.model));
    route.appendChild(Ui.row('Provider route', data.route.provider_route));
    route.appendChild(Ui.row('Endpoint', data.route.base_url));
    route.appendChild(Ui.row('Credential variable',
      data.route.api_key_env + (data.route.api_key_present ? ' · present' : ' · MISSING'),
      { state: keyState }));
    route.appendChild(Ui.row('Reachability', data.route.reachability, { state: 'warn' }));
    route.appendChild(Ui.row('Why', data.route.reachability_reason, { mono: false }));
    host.appendChild(route);

    /* --- activity --- */
    var activity = Ui.section('Activity', 'Counters kept by this process since it started.');
    activity.appendChild(Ui.row('Requests served', String(data.activity.requests_served)));
    activity.appendChild(Ui.row('Turns completed', String(data.activity.turns_completed)));
    activity.appendChild(Ui.row('Turns failed', String(data.activity.turns_failed),
      { state: data.activity.turns_failed > 0 ? 'bad' : 'ok' }));
    activity.appendChild(Ui.row('Uptime', Ui.duration(data.uptime_s * 1000)));
    activity.appendChild(Ui.row('Cost', data.activity.cost_usd == null ? null : data.activity.cost_usd,
      { state: 'warn', title: data.activity.cost_reason }));
    activity.appendChild(Ui.row('Cost note', data.activity.cost_reason, { mono: false }));
    host.appendChild(activity);

    /* --- current session --- */
    var session = Ui.section('Current session', 'The session updated most recently.');
    if (!data.session) {
      session.appendChild(Ui.el('div', 'state empty',
        'No session yet. Sending a message creates one.'));
    } else {
      var s = data.session;
      session.appendChild(Ui.row('Name', s.name));
      session.appendChild(Ui.row('Id', s.id));
      session.appendChild(Ui.row('Messages', String(s.messages)));
      session.appendChild(Ui.row('Turns', String(s.turns)));
      session.appendChild(Ui.row('Tokens in / out',
        Ui.tokens(s.input_tokens) + ' / ' + Ui.tokens(s.output_tokens)));
      session.appendChild(Ui.row('Created', Ui.stamp(s.created_s)));
      session.appendChild(Ui.row('Updated', Ui.stamp(s.updated_s)));
      if (s.last) {
        var last = Ui.el('div', 'subgrid');
        last.appendChild(Ui.row('Last turn', s.last.stop_reason,
          { state: s.last.error ? 'bad' : (s.last.stop_reason === 'completed' ? 'ok' : 'warn') }));
        last.appendChild(Ui.row('Iterations', String(s.last.iterations)));
        last.appendChild(Ui.row('Tool calls', String(s.last.tool_calls)));
        last.appendChild(Ui.row('Duration', Ui.duration(s.last.duration_ms)));
        last.appendChild(Ui.row('Tokens', Ui.tokens(s.last.input_tokens) + ' → ' +
          Ui.tokens(s.last.output_tokens)));
        if (s.last.error) {
          last.appendChild(Ui.row('Error', s.last.error, { state: 'bad', mono: false }));
        }
        session.appendChild(last);
      } else {
        session.appendChild(Ui.el('div', 'state empty',
          'This session has no finished turn yet.'));
      }
    }
    host.appendChild(session);

    /* --- capabilities --- */
    var caps = Ui.section('Capabilities', 'Which lanes are wired on this process.');
    caps.appendChild(Ui.row('Auth mode', data.capabilities.auth_mode));
    caps.appendChild(Ui.row('Graph index', data.capabilities.graph ? 'on' : 'off',
      { state: data.capabilities.graph ? 'ok' : 'warn' }));
    caps.appendChild(Ui.row('Harness library', data.capabilities.harness_library ? 'on' : 'off',
      { state: data.capabilities.harness_library ? 'ok' : 'warn' }));
    caps.appendChild(Ui.row('Tool writes', data.capabilities.tool_writes ? 'enabled' : 'disabled',
      { state: data.capabilities.tool_writes ? 'warn' : 'ok' }));
    caps.appendChild(Ui.row('Write policy', data.capabilities.write_policy, { mono: false }));
    host.appendChild(caps);

    /* --- limits --- */
    var limits = Ui.section('Limits', 'Enforced by the process, not by the UI.');
    var l = data.limits;
    limits.appendChild(Ui.row('Iterations per turn', String(l.max_iterations)));
    limits.appendChild(Ui.row('Tool calls per turn', String(l.max_tool_calls)));
    limits.appendChild(Ui.row('Turn duration', l.max_turn_duration_s + ' s'));
    limits.appendChild(Ui.row('Tool timeout', l.tool_timeout_s + ' s'));
    limits.appendChild(Ui.row('Sessions', String(l.max_sessions)));
    limits.appendChild(Ui.row('Transcript messages', String(l.max_transcript_messages)));
    limits.appendChild(Ui.row('Request body', Ui.bytes(l.max_request_bytes)));
    limits.appendChild(Ui.row('Rate limit', l.rate_limit_per_window + ' / ' +
      l.rate_window_s + ' s'));
    host.appendChild(limits);

    /* --- honest gaps --- */
    if (data.unavailable && data.unavailable.length) {
      var gaps = Ui.section('Not reported', 'Fields this server cannot answer, and why.');
      for (var i = 0; i < data.unavailable.length; i++) {
        var gap = data.unavailable[i];
        gaps.appendChild(Ui.row(gap.field, gap.reason, { state: 'bad', mono: false }));
      }
      host.appendChild(gaps);
    }

    if (data.config_errors && data.config_errors.length) {
      var errors = Ui.section('Configuration errors', 'The loaded configuration failed validation.');
      for (var j = 0; j < data.config_errors.length; j++) {
        errors.appendChild(Ui.row('error', data.config_errors[j], { state: 'bad', mono: false }));
      }
      host.appendChild(errors);
    }
  }

  /* ================================================================== *
   * Sessions
   * ================================================================== */

  var sessionFilter = '';
  var sessionTagFilter = null;

  Console.register({
    id: 'sessions',
    label: 'Sessions',
    hint: 'Search, rename, pin, tag, clear',
    watch: ['sessions', 'turn'],
    render: function (host, ctx) {
      Ui.loading(host, 'Reading sessions');
      Api.refreshSessions().then(function (result) {
        if (!result.ok) {
          Ui.error(host, 'Sessions unavailable', result, function () { Console.refresh(); });
          return;
        }
        drawSessions(host, result.value);
      });
    }
  });

  function drawSessions(host, data) {
    Ui.clear(host);

    var toolbar = Ui.el('div', 'toolbar');
    var search = Ui.input({
      placeholder: 'Filter by name, id, tag or preview',
      value: sessionFilter,
      ariaLabel: 'Filter sessions'
    });
    search.addEventListener('input', function () {
      sessionFilter = search.value;
      renderList(listHost);
    });
    toolbar.appendChild(search);

    var tagSelect = Ui.el('select', 'input');
    tagSelect.setAttribute('aria-label', 'Filter by tag');
    var all = Ui.el('option', null, 'All tags');
    all.value = '';
    tagSelect.appendChild(all);
    for (var t = 0; t < (data.tags || []).length; t++) {
      var option = Ui.el('option', null, data.tags[t].name + ' (' + data.tags[t].usage + ')');
      option.value = data.tags[t].id;
      if (sessionTagFilter === data.tags[t].id) option.selected = true;
      tagSelect.appendChild(option);
    }
    tagSelect.addEventListener('change', function () {
      sessionTagFilter = tagSelect.value || null;
      renderList(listHost);
    });
    toolbar.appendChild(tagSelect);

    toolbar.appendChild(Ui.button('New session', function () {
      Api.api.newSession().then(function (result) {
        if (!result.ok) {
          Ui.error(listHost, 'Could not start a session', result);
          return;
        }
        Api.setSession(result.value.session_id);
        Api.refreshSessions().then(function () { Console.refresh(); });
      });
    }, { variant: 'primary', title: 'Start a fresh conversation' }));

    toolbar.appendChild(Ui.button('Refresh', function () { Console.refresh(); }, { variant: 'ghost' }));
    host.appendChild(toolbar);

    var meta = Ui.el('div', 'meta-line');
    meta.textContent = data.count + ' of ' + data.max + ' sessions · ' +
      (data.tags || []).length + ' tags · names up to ' + data.rename_max_chars + ' chars';
    host.appendChild(meta);

    var listHost = Ui.el('div', 'session-list');
    host.appendChild(listHost);
    renderList(listHost);

    /* --- tag manager --- */
    host.appendChild(tagManager(data));

    function renderList(target) {
      Ui.clear(target);
      var needle = sessionFilter.trim().toLowerCase();
      var shown = 0;
      for (var i = 0; i < data.sessions.length; i++) {
        var session = data.sessions[i];
        if (sessionTagFilter) {
          var has = false;
          for (var k = 0; k < session.tags.length; k++) {
            if (session.tags[k].id === sessionTagFilter) { has = true; break; }
          }
          if (!has) continue;
        }
        if (needle && !matches(session, needle)) continue;
        target.appendChild(sessionCard(session, data));
        shown++;
      }
      if (!shown) {
        Ui.empty(target,
          needle || sessionTagFilter ? 'No session matches the filter' : 'No sessions yet',
          needle || sessionTagFilter
            ? 'Clear the filter to see every session.'
            : 'Send a message from the composer to create one.');
      }
    }

    function matches(session, needle) {
      if (session.name.toLowerCase().indexOf(needle) >= 0) return true;
      if (session.id.toLowerCase().indexOf(needle) >= 0) return true;
      if (session.preview && session.preview.toLowerCase().indexOf(needle) >= 0) return true;
      for (var i = 0; i < session.tags.length; i++) {
        if (session.tags[i].name.toLowerCase().indexOf(needle) >= 0) return true;
      }
      return false;
    }
  }

  function sessionCard(session, data) {
    var card = Ui.el('article', 'session-card' + (session.id === state.sessionId ? ' active' : ''));
    var head = Ui.el('div', 'session-head');

    var title = Ui.el('button', 'session-title', session.name);
    title.type = 'button';
    title.title = session.named ? 'Rename' : 'Give this session a name';
    title.addEventListener('click', function () { startRename(card, session); });
    head.appendChild(title);

    if (session.pinned) head.appendChild(Ui.badge('pinned', 'ok'));

    for (var i = 0; i < session.tags.length; i++) {
      var dot = Ui.tagDot(session.tags[i]);
      head.appendChild(dot);
    }

    var spacer = Ui.el('span', 'spacer');
    head.appendChild(spacer);
    head.appendChild(Ui.el('span', 'session-age', Ui.ago(session.updated_s)));
    card.appendChild(head);

    if (session.preview) {
      card.appendChild(Ui.el('p', 'session-preview', session.preview));
    }

    var facts = Ui.el('div', 'session-facts');
    facts.appendChild(Ui.el('span', null, session.messages + ' msgs'));
    facts.appendChild(Ui.el('span', null, session.turns + ' turns'));
    facts.appendChild(Ui.el('span', null, Ui.tokens(session.input_tokens) + '→' +
      Ui.tokens(session.output_tokens) + ' tok'));
    if (session.last) {
      facts.appendChild(Ui.el('span', 'stop-' + session.last.stop_reason,
        session.last.stop_reason));
      facts.appendChild(Ui.el('span', null, Ui.duration(session.last.duration_ms)));
    } else {
      facts.appendChild(Ui.el('span', 'gap', 'no finished turn'));
    }
    card.appendChild(facts);

    if (session.tool_events && session.tool_events.length) {
      var tools = Ui.el('div', 'session-tools');
      var recent = session.tool_events.slice(-4);
      for (var j = 0; j < recent.length; j++) {
        var event = recent[j];
        var chip = Ui.el('span', 'tool-chip ' + (event.status === 'ok' ? 'ok' : 'bad'),
          event.name + ' · ' + event.status);
        chip.title = event.arguments_preview;
        tools.appendChild(chip);
      }
      card.appendChild(tools);
    }

    var actions = Ui.el('div', 'session-actions');
    actions.appendChild(Ui.button('Open', function () {
      Api.setSession(session.id);
      Console.open('chat');
    }, { variant: 'small' }));
    actions.appendChild(Ui.button(session.pinned ? 'Unpin' : 'Pin', function () {
      Api.api.pinSession(session.id, !session.pinned).then(function (result) {
        if (!result.ok) { Ui.error(card, 'Pin failed', result); return; }
        Api.refreshSessions();
      });
    }, { variant: 'small ghost' }));
    actions.appendChild(Ui.button('Tags', function () {
      openTagPicker(card, session, data);
    }, { variant: 'small ghost' }));
    actions.appendChild(Ui.button('Clear', function () {
      if (!window.confirm('Clear "' + session.name + '"? The transcript is dropped from memory.')) {
        return;
      }
      Api.api.clearSession(session.id).then(function (result) {
        if (!result.ok) { Ui.error(card, 'Clear failed', result); return; }
        if (state.sessionId === session.id) Api.setSession(null);
        Api.refreshSessions();
      });
    }, { variant: 'small danger' }));
    card.appendChild(actions);

    return card;
  }

  function startRename(card, session) {
    var head = card.querySelector('.session-head');
    if (!head || head.querySelector('.rename-input')) return;
    var wrap = Ui.el('div', 'rename-row');
    var field = Ui.input({
      value: session.name,
      maxLength: 120,
      ariaLabel: 'Session name',
      placeholder: 'Leave blank to use the generated name'
    });
    field.classList.add('rename-input');
    var save = Ui.button('Save', function () {
      Api.api.renameSession(session.id, field.value).then(function (result) {
        if (!result.ok) { Ui.error(card, 'Rename failed', result); return; }
        Api.refreshSessions();
      });
    }, { variant: 'small primary' });
    var cancel = Ui.button('Cancel', function () {
      wrap.parentNode && wrap.parentNode.removeChild(wrap);
    }, { variant: 'small ghost' });
    field.addEventListener('keydown', function (event) {
      if (event.key === 'Enter') { event.preventDefault(); save.click(); }
      if (event.key === 'Escape') { event.preventDefault(); cancel.click(); }
    });
    wrap.appendChild(field);
    wrap.appendChild(save);
    wrap.appendChild(cancel);
    head.parentNode.insertBefore(wrap, head.nextSibling);
    field.focus();
    field.select();
  }

  function openTagPicker(card, session, data) {
    var existing = card.querySelector('.tag-picker');
    if (existing) { existing.parentNode.removeChild(existing); return; }

    var picker = Ui.el('div', 'tag-picker');
    var assigned = {};
    for (var i = 0; i < session.tags.length; i++) assigned[session.tags[i].id] = true;

    if (!(data.tags || []).length) {
      picker.appendChild(Ui.el('p', 'state empty',
        'No tags exist yet. Create one below, then assign it here.'));
    }

    for (var j = 0; j < (data.tags || []).length; j++) {
      (function (tag) {
        var on = !!assigned[tag.id];
        var chip = Ui.el('button', 'tag-choice' + (on ? ' on' : ''));
        chip.type = 'button';
        chip.appendChild(Ui.tagDot(tag));
        chip.appendChild(Ui.el('span', null, tag.name));
        chip.setAttribute('aria-pressed', on ? 'true' : 'false');
        chip.addEventListener('click', function () {
          var add = on ? [] : [tag.id];
          var remove = on ? [tag.id] : [];
          Api.api.tagSession(session.id, add, remove).then(function (result) {
            if (!result.ok) { Ui.error(card, 'Tag change failed', result); return; }
            Api.refreshSessions();
          });
        });
        picker.appendChild(chip);
      })(data.tags[j]);
    }

    var close = Ui.button('Close', function () {
      picker.parentNode && picker.parentNode.removeChild(picker);
    }, { variant: 'small ghost' });
    picker.appendChild(close);
    card.appendChild(picker);
  }

  function tagManager(data) {
    var group = Ui.section('Tag catalog',
      'Tags are classification marks, not run states. Deleting one unlinks it everywhere.');

    var list = Ui.el('div', 'tag-list');
    for (var i = 0; i < (data.tags || []).length; i++) {
      (function (tag) {
        var chip = Ui.el('span', 'tag-chip');
        chip.appendChild(Ui.tagDot(tag));
        chip.appendChild(Ui.el('span', 'tag-name', tag.name));
        chip.appendChild(Ui.el('span', 'tag-usage', String(tag.usage)));
        var remove = Ui.button('×', function () {
          var message = 'Delete "' + tag.name + '"? It is on ' + tag.usage +
            ' session(s); deleting the tag does not delete those sessions.';
          if (!window.confirm(message)) return;
          Api.api.deleteTag(tag.id).then(function (result) {
            if (!result.ok) { Ui.error(group, 'Delete failed', result); return; }
            Api.refreshSessions();
          });
        }, { variant: 'tiny danger', title: 'Delete tag' });
        chip.appendChild(remove);
        list.appendChild(chip);
      })(data.tags[i]);
    }
    if (!(data.tags || []).length) {
      list.appendChild(Ui.el('span', 'gap', 'No tags yet.'));
    }
    group.appendChild(list);

    var colors = ['red', 'orange', 'yellow', 'green', 'blue', 'purple', 'gray', 'pink',
                  'coral', 'teal', 'indigo', 'white'];
    var nameField = Ui.input({ placeholder: 'New tag name', maxLength: 80, ariaLabel: 'New tag name' });
    var colorField = Ui.el('select', 'input');
    colorField.setAttribute('aria-label', 'Tag colour');
    for (var c = 0; c < colors.length; c++) {
      var opt = Ui.el('option', null, colors[c]);
      opt.value = colors[c];
      colorField.appendChild(opt);
    }
    var add = Ui.button('Create', function () {
      Api.api.createTag(nameField.value, colorField.value).then(function (result) {
        if (!result.ok) { Ui.error(group, 'Create failed', result); return; }
        Api.refreshSessions();
      });
    }, { variant: 'small primary' });

    var row = Ui.el('div', 'inline-form');
    row.appendChild(nameField);
    row.appendChild(colorField);
    row.appendChild(add);
    group.appendChild(row);
    return group;
  }

  /* ================================================================== *
   * Tools
   * ================================================================== */

  Console.register({
    id: 'tools',
    label: 'Tools',
    hint: 'Registry definitions, effect class, approval requirement, last result',
    watch: ['sessions'],
    render: function (host) {
      Ui.loading(host, 'Reading the tool registry');
      Api.api.tools().then(function (result) {
        if (!result.ok) {
          Ui.error(host, 'Tool registry unavailable', result, function () { Console.refresh(); });
          return;
        }
        drawTools(host, result.value);
      });
    }
  });

  function drawTools(host, data) {
    Ui.clear(host);

    var policy = Ui.section('Execution policy', data.write_policy);
    policy.appendChild(Ui.row('Registered tools', String(data.count)));
    policy.appendChild(Ui.row('Writes in this context', data.write_allowed ? 'enabled' : 'disabled',
      { state: data.write_allowed ? 'warn' : 'ok' }));
    host.appendChild(policy);

    for (var i = 0; i < data.tools.length; i++) {
      host.appendChild(toolCard(data.tools[i]));
    }
  }

  function toolCard(tool) {
    var card = Ui.el('article', 'tool-card');
    var head = Ui.el('div', 'tool-head');
    head.appendChild(Ui.el('h4', 'tool-name', tool.name));
    head.appendChild(Ui.badge(tool.effect, effectState(tool.effect)));
    head.appendChild(Ui.badge(tool.category, 'muted'));
    if (tool.requires_approval) head.appendChild(Ui.badge('needs approval', 'warn'));
    if (!tool.enabled) head.appendChild(Ui.badge('disabled', 'bad'));
    card.appendChild(head);

    card.appendChild(Ui.el('p', 'tool-desc', tool.description));

    if (tool.disabled_reason) {
      card.appendChild(Ui.el('p', 'tool-disabled', tool.disabled_reason));
    }

    if (tool.required_parameters.length || tool.parameters.length) {
      var params = Ui.el('div', 'tool-params');
      params.appendChild(Ui.el('span', 'tool-params-label', 'Parameters'));
      for (var i = 0; i < tool.parameters.length; i++) {
        var name = tool.parameters[i];
        var required = tool.required_parameters.indexOf(name) >= 0;
        params.appendChild(Ui.el('span', 'param' + (required ? ' required' : ''),
          name + (required ? '*' : '')));
      }
      card.appendChild(params);
    }

    var schema = Ui.el('details', 'tool-schema');
    schema.appendChild(Ui.el('summary', null, 'JSON schema'));
    schema.appendChild(Ui.pre(JSON.stringify(tool.schema, null, 2)));
    card.appendChild(schema);

    if (tool.last_result) {
      var last = Ui.el('div', 'tool-last');
      last.appendChild(Ui.el('span', 'tool-last-label',
        'Last result · ' + tool.last_result.status + ' · ' + Ui.ago(tool.last_result.at_s)));
      last.appendChild(Ui.el('div', 'tool-last-meta',
        'session ' + tool.last_result.session_id + ' · call ' + tool.last_result.call_id));
      if (tool.last_result.result_preview) {
        last.appendChild(Ui.pre(tool.last_result.result_preview));
      }
      card.appendChild(last);
    } else {
      card.appendChild(Ui.el('p', 'gap', 'No observed result in this process.'));
    }

    return card;
  }

  function effectState(effect) {
    if (effect === 'read_only') return 'ok';
    if (effect === 'mutating') return 'warn';
    return 'bad';
  }

  /* ================================================================== *
   * Approvals and audit
   * ================================================================== */

  Console.register({
    id: 'approvals',
    label: 'Approvals',
    hint: 'Pending effects, command classification, append-only audit',
    watch: ['sessions'],
    render: function (host) {
      Ui.loading(host, 'Reading the approval queue');
      Promise.all([Api.api.approvals(), Api.api.audit(80)]).then(function (results) {
        var approvals = results[0];
        var audit = results[1];
        if (!approvals.ok) {
          Ui.error(host, 'Approval queue unavailable', approvals,
            function () { Console.refresh(); });
          return;
        }
        drawApprovals(host, approvals.value, audit);
      });
    }
  });

  function drawApprovals(host, data, audit) {
    Ui.clear(host);

    var queue = Ui.section('Pending effects',
      'Each request pins its exact payload. Approving applies it once; nothing is reusable.');
    queue.appendChild(Ui.row('Pending', String(data.pending_count),
      { state: data.pending_count ? 'warn' : 'ok' }));
    queue.appendChild(Ui.row('Queue capacity', String(data.max_pending)));
    queue.appendChild(Ui.row('Request lifetime', data.effect_ttl_s + ' s'));
    queue.appendChild(Ui.row('Payload limit', Ui.bytes(data.max_effect_bytes)));
    queue.appendChild(Ui.row('Deny globs',
      data.deny_patterns.length ? data.deny_patterns.join(', ') : 'none configured',
      { state: data.deny_patterns.length ? 'ok' : 'warn', mono: true }));

    if (!data.pending.length) {
      queue.appendChild(Ui.el('div', 'state empty', 'No effect is waiting for a decision.'));
    } else {
      for (var i = 0; i < data.pending.length; i++) {
        queue.appendChild(pendingCard(data.pending[i]));
      }
    }
    host.appendChild(queue);

    /* --- command checker --- */
    var checker = Ui.section('Command classification',
      'Classified by the same policy engine the agent uses. This server never runs a ' +
      'console command: the verdict is information, not a button.');
    var field = Ui.input({
      placeholder: 'rm -rf build',
      ariaLabel: 'Command to classify'
    });
    var resultBox = Ui.el('div', 'verdict');
    var check = Ui.button('Classify', function () {
      Api.api.checkCommand(field.value).then(function (result) {
        Ui.clear(resultBox);
        if (!result.ok) {
          resultBox.appendChild(Ui.el('div', 'state error', result.message));
          return;
        }
        var v = result.value;
        resultBox.appendChild(Ui.row('Class', v.class,
          { state: v.class === 'safe' ? 'ok' : (v.class === 'hardline' ? 'bad' : 'warn') }));
        resultBox.appendChild(Ui.row('Rule', v.rule || '—'));
        resultBox.appendChild(Ui.row('Requires approval', v.requires_approval ? 'yes' : 'no'));
        resultBox.appendChild(Ui.row('Denied outright', v.denied_outright ? 'yes' : 'no',
          { state: v.denied_outright ? 'bad' : 'ok' }));
        resultBox.appendChild(Ui.row('Execution', v.execution, { state: 'warn' }));
        resultBox.appendChild(Ui.row('Why', v.execution_reason, { mono: false }));
        resultBox.appendChild(Ui.pre(v.preview));
      });
    }, { variant: 'small primary' });
    field.addEventListener('keydown', function (event) {
      if (event.key === 'Enter') { event.preventDefault(); check.click(); }
    });
    var row = Ui.el('div', 'inline-form');
    row.appendChild(field);
    row.appendChild(check);
    checker.appendChild(row);
    checker.appendChild(resultBox);
    host.appendChild(checker);

    /* --- audit --- */
    var auditGroup = Ui.section('Audit log',
      'Append-only. Entries are never rewritten; a decision is its own record.');
    if (!audit.ok) {
      auditGroup.appendChild(Ui.el('div', 'state error',
        'Audit unavailable — ' + audit.message));
    } else {
      var a = audit.value;
      auditGroup.appendChild(Ui.row('Entries shown', a.count + ' of ' + a.max));
      auditGroup.appendChild(Ui.row('Dropped from the ring', String(a.dropped),
        { state: a.dropped ? 'warn' : 'ok' }));
      var table = Ui.el('div', 'audit-table');
      var entries = a.entries.slice().reverse();
      for (var j = 0; j < entries.length; j++) {
        var entry = entries[j];
        var line = Ui.el('div', 'audit-row ' + entry.decision);
        line.appendChild(Ui.el('span', 'audit-seq', '#' + entry.seq));
        line.appendChild(Ui.el('span', 'audit-time', Ui.clock(entry.at_s)));
        line.appendChild(Ui.el('span', 'audit-kind', entry.kind));
        line.appendChild(Ui.el('span', 'audit-target', entry.target));
        line.appendChild(Ui.el('span', 'audit-detail', entry.detail));
        table.appendChild(line);
      }
      if (!entries.length) {
        table.appendChild(Ui.el('div', 'state empty', 'No audit entries yet.'));
      }
      auditGroup.appendChild(table);
    }
    host.appendChild(auditGroup);
  }

  function pendingCard(pending) {
    var card = Ui.el('article', 'pending-card');
    var head = Ui.el('div', 'pending-head');
    head.appendChild(Ui.el('span', 'pending-id', pending.request_id));
    head.appendChild(Ui.badge(pending.kind, 'warn'));
    if (pending.replaces) head.appendChild(Ui.badge('replaces existing', 'warn'));
    head.appendChild(Ui.el('span', 'spacer'));
    head.appendChild(Ui.el('span', 'pending-ttl', Ui.countdown(pending.seconds_left) + ' left'));
    card.appendChild(head);

    card.appendChild(Ui.row('Target', pending.target));
    card.appendChild(Ui.row('Reason', pending.reason, { mono: false }));
    card.appendChild(Ui.row('Digest', pending.digest));
    card.appendChild(Ui.row('Requested by', pending.actor));
    if (pending.session_id) card.appendChild(Ui.row('Session', pending.session_id));
    card.appendChild(Ui.pre(pending.preview));

    var actions = Ui.el('div', 'pending-actions');
    actions.appendChild(Ui.button('Approve once', function () {
      resolve(pending, 'once', card);
    }, { variant: 'primary small', title: 'Write exactly this payload, once' }));
    actions.appendChild(Ui.button('Deny', function () {
      resolve(pending, 'deny', card);
    }, { variant: 'danger small' }));
    card.appendChild(actions);
    return card;
  }

  function resolve(pending, choice, card) {
    var buttons = card.querySelectorAll('button');
    for (var i = 0; i < buttons.length; i++) buttons[i].disabled = true;
    Api.api.resolveApproval(pending.request_id, choice, pending.session_id)
      .then(function (result) {
        if (!result.ok) {
          Ui.error(card, 'Resolution failed', result);
          return;
        }
        var outcome = result.value;
        var note = Ui.el('div', 'resolve-note ' + (outcome.outcome === 'applied' ? 'ok' : 'warn'),
          outcome.outcome + ' — ' + outcome.detail);
        card.appendChild(note);
        Api.refreshSessions();
        setTimeout(function () { Console.refresh(); }, 400);
      });
  }
})();
