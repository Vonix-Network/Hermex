/* Zion panels — Workspace, Agents, Missions/Harness², Graph.
 *
 * Same rule as the core panels: a panel renders what the server returned, and an
 * unsupported lane renders the server's own reason in red instead of a plausible
 * card. The Agents panel is the clearest case: the endpoint answers
 * `state: "unavailable"` with a reason, and that is what the operator sees.
 */
(function () {
  'use strict';

  var Ui = window.ZionUi;
  var Api = window.ZionApi;
  var Console = window.ZionConsole;
  if (!Ui || !Api || !Console) return;

  /* ================================================================== *
   * Workspace
   * ================================================================== */

  var workspacePath = '.';

  Console.register({
    id: 'workspace',
    label: 'Workspace',
    hint: 'Jail-scoped tree, file read, bounded search, approved writes',
    watch: [],
    render: function (host) {
      Ui.loading(host, 'Reading the workspace root');
      Api.api.tree('.').then(function (result) {
        if (!result.ok) {
          Ui.error(host, 'Workspace unavailable', result, function () { Console.refresh(); });
          return;
        }
        drawWorkspace(host, result.value);
      });
    }
  });

  function drawWorkspace(host, root) {
    Ui.clear(host);

    var head = Ui.section('Workspace root',
      'Resolved by the server at startup. No request input can change it.');
    head.appendChild(Ui.row('Root', root.root));
    head.appendChild(Ui.row('Entries per page', String(root.max_entries)));
    host.appendChild(head);

    var toolbar = Ui.el('div', 'toolbar');
    var pathField = Ui.input({
      value: workspacePath,
      ariaLabel: 'Directory path inside the workspace',
      placeholder: '.'
    });
    pathField.addEventListener('keydown', function (event) {
      if (event.key === 'Enter') {
        event.preventDefault();
        workspacePath = pathField.value || '.';
        loadTree();
      }
    });
    toolbar.appendChild(pathField);
    toolbar.appendChild(Ui.button('Go', function () {
      workspacePath = pathField.value || '.';
      loadTree();
    }, { variant: 'small' }));
    toolbar.appendChild(Ui.button('Up', function () {
      var parts = workspacePath.split('/').filter(Boolean);
      parts.pop();
      workspacePath = parts.length ? parts.join('/') : '.';
      pathField.value = workspacePath;
      loadTree();
    }, { variant: 'small ghost' }));
    host.appendChild(toolbar);

    var treeHost = Ui.el('div', 'tree-host');
    host.appendChild(treeHost);

    var viewer = Ui.el('div', 'viewer-host');
    host.appendChild(viewer);

    var searchHost = Ui.el('div', 'search-host');
    host.appendChild(searchHost);

    loadTree();
    drawSearch(searchHost);

    function loadTree() {
      Ui.loading(treeHost, 'Reading ' + workspacePath);
      Api.api.tree(workspacePath).then(function (result) {
        if (!result.ok) {
          Ui.error(treeHost, 'Cannot list ' + workspacePath, result);
          return;
        }
        drawTree(treeHost, result.value);
      });
    }

    function drawTree(target, listing) {
      Ui.clear(target);
      var meta = Ui.el('div', 'meta-line');
      meta.textContent = listing.path + ' · ' + listing.entries.length + ' entries' +
        (listing.hidden ? ' · ' + listing.hidden + ' withheld by policy' : '') +
        (listing.truncated ? ' · truncated' : '');
      target.appendChild(meta);

      var table = Ui.el('div', 'file-table');
      if (listing.parent) {
        table.appendChild(fileRow('..', 'dir', null, function () {
          workspacePath = listing.parent;
          pathField.value = workspacePath;
          loadTree();
        }));
      }
      for (var i = 0; i < listing.entries.length; i++) {
        (function (entry) {
          var full = listing.path === '.' ? entry.name : listing.path + '/' + entry.name;
          table.appendChild(fileRow(
            entry.name + (entry.kind === 'dir' ? '/' : ''),
            entry.kind,
            entry,
            function () {
              if (entry.kind === 'dir') {
                workspacePath = full;
                pathField.value = workspacePath;
                loadTree();
              } else if (entry.kind === 'file') {
                openFile(full);
              } else {
                Ui.empty(viewer, 'This is a link',
                  'The console does not follow links, so there is nothing to open.');
              }
            }
          ));
        })(listing.entries[i]);
      }
      if (!listing.entries.length) {
        table.appendChild(Ui.el('div', 'state empty', 'This directory is empty.'));
      }
      target.appendChild(table);
    }

    function fileRow(name, kind, entry, onClick) {
      var row = Ui.el('button', 'file-row kind-' + kind);
      row.type = 'button';
      row.appendChild(Ui.el('span', 'file-name', name));
      row.appendChild(Ui.el('span', 'file-size',
        entry && entry.kind === 'file' ? Ui.bytes(entry.size) : ''));
      row.appendChild(Ui.el('span', 'file-modified',
        entry && entry.modified_s ? Ui.ago(entry.modified_s) : ''));
      row.addEventListener('click', onClick);
      return row;
    }

    function openFile(path) {
      Ui.loading(viewer, 'Reading ' + path);
      Api.api.file(path).then(function (result) {
        if (!result.ok) {
          Ui.error(viewer, 'Cannot read ' + path, result);
          return;
        }
        drawFile(viewer, result.value);
      });
    }

    function drawFile(target, file) {
      Ui.clear(target);
      var head = Ui.el('div', 'viewer-head');
      head.appendChild(Ui.el('span', 'viewer-path', file.path));
      head.appendChild(Ui.el('span', 'spacer'));
      head.appendChild(Ui.el('span', 'viewer-meta',
        file.total_lines + ' lines · ' + Ui.bytes(file.bytes) +
        (file.modified_s ? ' · ' + Ui.ago(file.modified_s) : '')));
      target.appendChild(head);

      if (file.truncated) {
        target.appendChild(Ui.el('div', 'warn-line',
          'The server reported this read as truncated.'));
      }
      target.appendChild(Ui.pre(file.text));

      var actions = Ui.el('div', 'viewer-actions');
      actions.appendChild(Ui.button('Request write', function () {
        openWriteDialog(target, file);
      }, { variant: 'small ghost', title: 'Queue an approved write of this file' }));
      target.appendChild(actions);
    }

    function openWriteDialog(target, file) {
      var existing = target.querySelector('.write-dialog');
      if (existing) { existing.parentNode.removeChild(existing); return; }

      var dialog = Ui.el('div', 'write-dialog');
      dialog.appendChild(Ui.el('h4', null, 'Request an approved write'));
      dialog.appendChild(Ui.el('p', 'hint',
        'The server stores this payload, validates it against the workspace jail, and ' +
        'waits for an approval. Nothing is written until you approve it in Approvals.'));

      var pathField2 = Ui.input({ value: file.path, ariaLabel: 'Write path' });
      var content = Ui.el('textarea', 'input textarea');
      content.value = file.text;
      content.rows = 12;
      content.setAttribute('aria-label', 'File content');
      var overwrite = Ui.el('input');
      overwrite.type = 'checkbox';
      overwrite.checked = true;
      var overwriteRow = Ui.el('label', 'checkbox-row');
      overwriteRow.appendChild(overwrite);
      overwriteRow.appendChild(Ui.el('span', null, 'Replace the existing file'));

      var status = Ui.el('div', 'dialog-status');

      var submit = Ui.button('Queue for approval', function () {
        Ui.clear(status);
        submit.disabled = true;
        Api.api.requestWrite(pathField2.value, content.value, overwrite.checked,
          Api.state.sessionId)
          .then(function (result) {
            submit.disabled = false;
            if (!result.ok) {
              status.appendChild(Ui.el('div', 'state error',
                result.message + (result.code ? ' · ' + result.code : '')));
              if (result.reason) {
                status.appendChild(Ui.el('div', 'state-reason', result.reason));
              }
              return;
            }
            var pending = result.value;
            status.appendChild(Ui.el('div', 'state ok',
              'Queued as ' + pending.request_id + ' · ' + Ui.countdown(pending.seconds_left) +
              ' to decide. Open Approvals to grant or deny it.'));
          });
      }, { variant: 'small primary' });

      var close = Ui.button('Close', function () {
        dialog.parentNode && dialog.parentNode.removeChild(dialog);
      }, { variant: 'small ghost' });

      dialog.appendChild(Ui.field('Path', pathField2));
      dialog.appendChild(Ui.field('Content', content));
      dialog.appendChild(overwriteRow);
      var actions = Ui.el('div', 'inline-form');
      actions.appendChild(submit);
      actions.appendChild(close);
      dialog.appendChild(actions);
      dialog.appendChild(status);
      target.appendChild(dialog);
    }

    function drawSearch(target) {
      var group = Ui.section('Search', 'Bounded content search under the workspace root.');
      var query = Ui.input({ placeholder: 'Search text', ariaLabel: 'Search query' });
      var results = Ui.el('div', 'search-results');
      var run = Ui.button('Search', function () {
        var text = query.value.trim();
        if (!text) { Ui.empty(results, 'Enter a search term'); return; }
        Ui.loading(results, 'Searching');
        Api.api.search('.', text, 100).then(function (result) {
          Ui.clear(results);
          if (!result.ok) {
            Ui.error(results, 'Search failed', result);
            return;
          }
          var data = result.value;
          var meta = Ui.el('div', 'meta-line');
          meta.textContent = data.hits.length + ' hits in ' + data.files_scanned +
            ' files' + (data.truncated ? ' · truncated at ' + data.max_hits : '');
          results.appendChild(meta);
          if (!data.hits.length) {
            results.appendChild(Ui.el('div', 'state empty', 'No file contains that text.'));
            return;
          }
          for (var i = 0; i < data.hits.length; i++) {
            (function (hit) {
              var line = Ui.el('button', 'hit-row');
              line.type = 'button';
              line.appendChild(Ui.el('span', 'hit-path', hit.path + ':' + hit.line));
              line.appendChild(Ui.el('span', 'hit-text', hit.text));
              line.addEventListener('click', function () { openFile(hit.path); });
              results.appendChild(line);
            })(data.hits[i]);
          }
        });
      }, { variant: 'small primary' });
      query.addEventListener('keydown', function (event) {
        if (event.key === 'Enter') { event.preventDefault(); run.click(); }
      });
      var row = Ui.el('div', 'inline-form');
      row.appendChild(query);
      row.appendChild(run);
      group.appendChild(row);
      group.appendChild(results);
      target.appendChild(group);
    }
  }

  /* ================================================================== *
   * Agents
   * ================================================================== */

  Console.register({
    id: 'agents',
    label: 'Agents',
    hint: 'Real sessions; the fleet API is not on this build',
    watch: ['sessions'],
    render: function (host) {
      Ui.loading(host, 'Reading agent state');
      Api.api.agents().then(function (result) {
        if (!result.ok) {
          Ui.error(host, 'Agent state unavailable', result, function () { Console.refresh(); });
          return;
        }
        drawAgents(host, result.value);
      });
    }
  });

  function drawAgents(host, data) {
    Ui.clear(host);

    if (data.state !== 'ok') {
      Ui.unavailable(host, 'No controllable agent fleet', data.reason);
    }

    var group = Ui.section('Live sessions',
      'Each row is a real conversation held by this process. Sessions are not agents: ' +
      'there is no spawn or stop control on this build.');
    group.appendChild(Ui.row('Session cap', String(data.max_sessions)));
    group.appendChild(Ui.row('Live', String(data.sessions.length)));

    if (!data.sessions.length) {
      group.appendChild(Ui.el('div', 'state empty', 'No session is open.'));
    } else {
      var table = Ui.el('div', 'agent-table');
      for (var i = 0; i < data.sessions.length; i++) {
        var agent = data.sessions[i];
        var row = Ui.el('div', 'agent-row');
        row.appendChild(Ui.el('span', 'agent-name', agent.name));
        row.appendChild(Ui.el('span', 'agent-id', agent.id));
        row.appendChild(Ui.el('span', 'agent-turns', agent.turns + ' turns'));
        row.appendChild(Ui.el('span', 'agent-when', Ui.ago(agent.updated_s)));
        row.appendChild(Ui.el('span', 'agent-stop',
          agent.last_stop_reason || 'no turn yet'));
        table.appendChild(row);
      }
      group.appendChild(table);
    }

    group.appendChild(Ui.el('div', 'unavailable-actions',
      'Spawn, stop and retry are unavailable because the server exposes no such route. ' +
      'A control that posts nowhere would be worse than its absence.'));
    host.appendChild(group);
  }

  /* ================================================================== *
   * Missions and Harness²
   * ================================================================== */

  Console.register({
    id: 'missions',
    label: 'Missions',
    hint: 'Harness² library, recursion modes, ledger identity',
    watch: [],
    render: function (host) {
      Ui.loading(host, 'Reading the improvement library');
      Promise.all([Api.api.missions(), Api.api.harness()]).then(function (results) {
        var missions = results[0];
        var harness = results[1];
        if (!missions.ok) {
          Ui.error(host, 'Mission state unavailable', missions,
            function () { Console.refresh(); });
          return;
        }
        drawMissions(host, missions.value, harness);
      });
    }
  });

  function drawMissions(host, data, harnessResult) {
    Ui.clear(host);

    var identity = Ui.section('Ledger identity',
      'A recursion run either lands exactly on this identity or is refused.');
    identity.appendChild(Ui.row('Rollouts per task', data.ledger_identity.rollouts_per_task));
    identity.appendChild(Ui.row('Sessions per task', data.ledger_identity.sessions_per_task));
    identity.appendChild(Ui.row('Rule', data.ledger_identity.detail, { mono: false }));
    host.appendChild(identity);

    var modes = Ui.section('Recursion modes');
    for (var i = 0; i < data.recursion_modes.length; i++) {
      var mode = data.recursion_modes[i];
      modes.appendChild(Ui.row(mode.mode + ' (' + mode.token + ')', mode.detail, { mono: false }));
    }
    host.appendChild(modes);

    var runState = Ui.section('Run state', data.reason);
    runState.appendChild(Ui.row('State', data.state,
      { state: data.state === 'unavailable' ? 'bad' : 'warn' }));
    host.appendChild(runState);

    /* --- runs ---
       The server serializes every stored run. Drawing none of them would hide
       real state, and an empty list is a fact worth stating rather than a gap. */
    var runs = data.runs || [];
    var runGroup = Ui.section('Stored runs', runs.length + ' run(s) in the library');
    if (!runs.length) {
      runGroup.appendChild(Ui.el('div', 'state empty',
        data.state === 'unavailable'
          ? 'No runs to read: ' + data.reason
          : 'The library holds no stored run yet.'));
    }
    for (var r = 0; r < runs.length; r++) {
      var run = runs[r];
      var card = Ui.section(run.domain + ' / ' + run.task_id,
        'run #' + run.seq);
      card.appendChild(Ui.row('State', run.state,
        { state: run.state === 'ok' || run.state === 'stored' ? 'ok' : 'warn' }));
      if (run.always_on_chars !== null && run.always_on_chars !== undefined) {
        card.appendChild(Ui.row('Always-on size', run.always_on_chars + ' chars'));
      }
      if (run.lesson) {
        card.appendChild(Ui.row('Lesson', run.lesson.text || String(run.lesson),
          { mono: false }));
      }
      runGroup.appendChild(card);
    }
    host.appendChild(runGroup);

    /* --- library --- */
    var library = data.library;
    var libGroup = Ui.section('Improvement library',
      'Read-only view of the stored harnesses, lessons and components.');
    libGroup.appendChild(Ui.row('State', library.state,
      { state: library.state === 'ok' ? 'ok' : 'bad' }));
    libGroup.appendChild(Ui.row('Detail', library.reason, { mono: false }));
    if (library.root) libGroup.appendChild(Ui.row('Root', library.root));
    libGroup.appendChild(Ui.row('Stored harnesses', String(library.total_entries)));
    libGroup.appendChild(Ui.row('Lessons', String(library.total_lessons)));
    if (library.truncated) {
      libGroup.appendChild(Ui.row('Truncated', 'yes — the library exceeded the read budget',
        { state: 'warn', mono: false }));
    }

    if (!library.domains.length) {
      libGroup.appendChild(Ui.el('div', 'state empty',
        library.state === 'ok'
          ? 'The library is readable and holds no domain yet.'
          : 'No library to read.'));
    }

    for (var d = 0; d < library.domains.length; d++) {
      libGroup.appendChild(domainCard(library.domains[d]));
    }
    host.appendChild(libGroup);

    /* --- surface --- */
    if (harnessResult && harnessResult.ok) {
      host.appendChild(surfaceCard(harnessResult.value));
    } else if (harnessResult) {
      var failed = Ui.section('Harness surface');
      failed.appendChild(Ui.el('div', 'state error',
        'Surface unavailable — ' + harnessResult.message));
      host.appendChild(failed);
    }
  }

  function domainCard(domain) {
    var card = Ui.el('article', 'domain-card');
    var head = Ui.el('div', 'domain-head');
    head.appendChild(Ui.el('h4', 'domain-name', domain.name));
    head.appendChild(Ui.badge(domain.entries.length + ' entries', 'muted'));
    if (domain.truncated) head.appendChild(Ui.badge('truncated', 'warn'));
    if (domain.error) head.appendChild(Ui.badge('inconsistent', 'bad'));
    card.appendChild(head);

    if (domain.error) {
      card.appendChild(Ui.el('p', 'domain-error', domain.error));
    }

    if (domain.index_preview) {
      var details = Ui.el('details', 'index-preview');
      details.appendChild(Ui.el('summary', null, 'INDEX.md'));
      details.appendChild(Ui.pre(domain.index_preview));
      card.appendChild(details);
    }

    for (var i = 0; i < domain.entries.length; i++) {
      var entry = domain.entries[i];
      var row = Ui.el('div', 'entry-row');
      row.appendChild(Ui.el('span', 'entry-task', entry.task_id));
      row.appendChild(Ui.el('span', 'entry-seq', '#' + entry.seq));
      row.appendChild(Ui.el('span', 'entry-components',
        entry.components.length + ' components'));
      row.appendChild(Ui.el('span', 'entry-chars',
        entry.always_on_chars == null ? '—' : entry.always_on_chars + ' chars always-on'));
      if (entry.lesson) {
        var lesson = Ui.el('div', 'entry-lesson');
        lesson.appendChild(Ui.el('span', 'lesson-dim', entry.lesson.dimension));
        lesson.appendChild(Ui.el('span', 'lesson-text', entry.lesson.statement));
        row.appendChild(lesson);
      }
      card.appendChild(row);
    }
    return card;
  }

  function surfaceCard(harness) {
    var group = Ui.section('Harness surface',
      'The editable surface the engine actually enforces. Read from the same spec the CLI uses.');
    group.appendChild(Ui.row('Surface', harness.surface));
    group.appendChild(Ui.row('Always-on cap', harness.always_on_max + ' chars'));
    group.appendChild(Ui.row('Cap reason', harness.always_on_cap_reason, { mono: false }));

    var files = Ui.el('div', 'chip-row');
    for (var i = 0; i < harness.always_on.length; i++) {
      files.appendChild(Ui.el('span', 'chip', harness.always_on[i]));
    }
    group.appendChild(Ui.row('Always-on files', files));

    group.appendChild(Ui.row('Skills', harness.skill_dir + '/'));
    group.appendChild(Ui.row('Subagents', harness.subagent_dir + '/'));
    group.appendChild(Ui.row('Scripts', harness.script_dir + '/'));
    group.appendChild(Ui.row('Plugins', (harness.plugin_dir || 'none') + '/'));

    var components = Ui.el('div', 'component-grid');
    for (var j = 0; j < harness.components.length; j++) {
      var component = harness.components[j];
      var card = Ui.el('div', 'component' + (component.always_on ? ' always-on' : ''));
      card.appendChild(Ui.el('span', 'component-label', component.label));
      card.appendChild(Ui.el('span', 'component-id', component.id));
      card.appendChild(Ui.el('span', 'component-load', component.loading));
      components.appendChild(card);
    }
    group.appendChild(components);
    return group;
  }

  /* ================================================================== *
   * Graph
   * ================================================================== */

  Console.register({
    id: 'graph',
    label: 'Graph',
    hint: 'Startup-rooted workspace index; containment edges only',
    watch: [],
    render: function (host) {
      Ui.loading(host, 'Indexing the workspace');
      Api.api.graph().then(function (result) {
        if (!result.ok) {
          /* The graph endpoint answers 404 with a reason when it is not
             configured. That is an honest "off", not a crash. */
          Ui.unavailable(host, 'Graph indexing is off', result.message);
          return;
        }
        drawGraph(host, result.value);
      });
    }
  });

  function drawGraph(host, graph) {
    Ui.clear(host);

    var head = Ui.section('Index',
      'Parent → child containment only. This server knows no import or call edges, ' +
      'so none are drawn.');
    head.appendChild(Ui.row('Root', graph.root));
    head.appendChild(Ui.row('Nodes',
      graph.stats.nodes + ' (' + graph.stats.dirs + ' dirs · ' + graph.stats.files + ' files)'));
    head.appendChild(Ui.row('Edges', String(graph.stats.edges)));
    if (graph.truncated) {
      head.appendChild(Ui.row('Truncated', 'yes — the index hit its budget',
        { state: 'warn', mono: false }));
    }
    host.appendChild(head);

    var extensions = {};
    for (var i = 0; i < graph.nodes.length; i++) {
      var node = graph.nodes[i];
      if (node.kind === 'file' && node.ext) {
        extensions[node.ext] = (extensions[node.ext] || 0) + 1;
      }
    }
    var pairs = Object.keys(extensions).map(function (key) {
      return [key, extensions[key]];
    }).sort(function (a, b) { return b[1] - a[1]; }).slice(0, 10);

    if (pairs.length) {
      var types = Ui.section('File types');
      var chips = Ui.el('div', 'chip-row');
      for (var j = 0; j < pairs.length; j++) {
        chips.appendChild(Ui.el('span', 'chip', '.' + pairs[j][0] + ' ' + pairs[j][1]));
      }
      types.appendChild(chips);
      host.appendChild(types);
    }

    var tree = Ui.section('Tree');
    var byParent = {};
    for (var k = 0; k < graph.nodes.length; k++) {
      var item = graph.nodes[k];
      var parentKey = item.parent == null ? -1 : item.parent;
      if (!byParent[parentKey]) byParent[parentKey] = [];
      byParent[parentKey].push(item);
    }

    var budget = 300;
    var shown = 0;
    var box = Ui.el('div', 'graph-tree');

    function walk(parentId, depth) {
      if (shown >= budget) return;
      var children = (byParent[parentId] || []).slice().sort(function (a, b) {
        if (a.kind !== b.kind) return a.kind === 'dir' ? -1 : 1;
        return a.label.localeCompare(b.label);
      });
      for (var index = 0; index < children.length; index++) {
        if (shown >= budget) return;
        shown++;
        var child = children[index];
        var line = Ui.el('div', 'graph-line');
        line.style.paddingLeft = (depth * 12) + 'px';
        line.appendChild(Ui.el('span', 'graph-icon', child.kind === 'dir' ? '▸' : '·'));
        line.appendChild(Ui.el('span', 'graph-label' + (child.kind === 'dir' ? ' dir' : ''),
          child.label));
        box.appendChild(line);
        if (child.kind === 'dir') walk(child.id, depth + 1);
      }
    }
    walk(0, 0);

    if (shown < graph.stats.nodes) {
      tree.appendChild(Ui.el('div', 'meta-line',
        'Showing the first ' + shown + ' of ' + graph.stats.nodes + ' nodes.'));
    }
    tree.appendChild(box);
    host.appendChild(tree);
  }
})();
