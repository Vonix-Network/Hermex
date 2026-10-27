/* Zion console shell — the pane host and its router.
 *
 * The orb owns the canvas. This module owns everything to the right of it: the
 * tab strip, the pane host, and the lifecycle of one visible panel at a time.
 *
 * A panel is a function `render(host, ctx)` plus a title. Panels register
 * themselves; this module never imports one directly, so a new panel is one
 * `register` call and cannot break the shell.
 *
 * Behaviour held here, once:
 *   - Only the visible panel fetches. A hidden panel is not polled, because a
 *     console that quietly hits eight endpoints every few seconds is a bug.
 *   - The visible panel re-renders on the shared-state events it declares.
 *   - A panel that throws renders its own error state instead of taking the
 *     shell down with it.
 *   - The tab strip is a real tablist: arrow keys, Home/End, aria-selected.
 */
(function () {
  'use strict';

  var Ui = window.ZionUi;
  var Api = window.ZionApi;
  if (!Ui || !Api) {
    console.error('[zion] console shell needs zion-ui.js and zion-api.js');
    return;
  }

  var panels = [];
  var byId = {};
  var activeId = null;
  var host = null;
  var tabsHost = null;
  var cleanups = [];
  var subscribed = null;

  /** Register one panel. */
  function register(spec) {
    if (!spec || !spec.id || typeof spec.render !== 'function') {
      console.error('[zion] invalid panel spec', spec);
      return;
    }
    if (byId[spec.id]) {
      console.error('[zion] duplicate panel id', spec.id);
      return;
    }
    var panel = {
      id: spec.id,
      label: spec.label || spec.id,
      hint: spec.hint || '',
      /** Shared-state events that should re-render this panel. */
      watch: spec.watch || [],
      render: spec.render
    };
    panels.push(panel);
    byId[panel.id] = panel;
    if (tabsHost) buildTabs();
  }

  function list() {
    return panels.slice();
  }

  function current() {
    return activeId ? byId[activeId] : null;
  }

  /* ------------------------------------------------------------------ *
   * rendering
   * ------------------------------------------------------------------ */

  function runCleanups() {
    for (var i = 0; i < cleanups.length; i++) {
      try { cleanups[i](); } catch (e) { console.error('[zion] cleanup failed', e); }
    }
    cleanups = [];
  }

  function renderActive() {
    var panel = current();
    if (!panel || !host) return;
    runCleanups();
    Ui.clear(host);
    host.className = 'pane-body';
    var ctx = {
      host: host,
      api: Api,
      ui: Ui,
      /** A panel that starts a timer or subscription registers its teardown here. */
      onCleanup: function (fn) { if (typeof fn === 'function') cleanups.push(fn); },
      refreshSessions: Api.refreshSessions,
      refreshTags: Api.refreshTags,
      openPanel: open
    };
    try {
      panel.render(host, ctx);
    } catch (error) {
      console.error('[zion] panel ' + panel.id + ' threw', error);
      Ui.error(host, panel.label + ' could not render',
        Api.fail(error && error.message ? error.message : String(error), 0, 'panel_error'));
    }
  }

  function onStateChange(state, reason) {
    var panel = current();
    if (!panel) return;
    if (panel.watch.indexOf(reason) >= 0 || panel.watch.indexOf('*') >= 0) {
      renderActive();
    }
  }

  function ensureSubscribed() {
    if (subscribed) return;
    subscribed = Api.subscribe(onStateChange);
  }

  /* ------------------------------------------------------------------ *
   * tabs
   * ------------------------------------------------------------------ */

  function buildTabs() {
    if (!tabsHost) return;
    Ui.clear(tabsHost);
    for (var i = 0; i < panels.length; i++) {
      var panel = panels[i];
      var tab = Ui.el('button', 'tab' + (panel.id === activeId ? ' on' : ''), panel.label);
      tab.type = 'button';
      tab.dataset.panel = panel.id;
      tab.id = 'tab-' + panel.id;
      tab.setAttribute('role', 'tab');
      tab.setAttribute('aria-selected', panel.id === activeId ? 'true' : 'false');
      tab.setAttribute('aria-controls', 'pane-host');
      tab.tabIndex = panel.id === activeId ? 0 : -1;
      if (panel.hint) tab.title = panel.hint;
      tab.addEventListener('click', function (event) {
        open(event.currentTarget.dataset.panel);
      });
      tabsHost.appendChild(tab);
    }
    Ui.tabKeys(tabsHost, '.tab');
  }

  function open(id) {
    var panel = byId[id];
    if (!panel) return false;
    activeId = id;
    var tabs = tabsHost ? tabsHost.querySelectorAll('.tab') : [];
    for (var i = 0; i < tabs.length; i++) {
      var on = tabs[i].dataset.panel === id;
      tabs[i].classList.toggle('on', on);
      tabs[i].setAttribute('aria-selected', on ? 'true' : 'false');
      tabs[i].tabIndex = on ? 0 : -1;
    }
    renderActive();
    return true;
  }

  /** Re-render the visible panel on demand (a refresh button, a retry). */
  function refresh() {
    renderActive();
  }

  /**
   * Mount the shell into a container.
   *
   * `options.tabs` is the element that receives the tab buttons; `options.host`
   * is the element that receives the panel body.
   */
  function mount(options) {
    var opts = options || {};
    tabsHost = opts.tabs || null;
    host = opts.host || null;
    if (!host) {
      console.error('[zion] console mount needs a host element');
      return;
    }
    ensureSubscribed();
    buildTabs();
    var first = opts.initial && byId[opts.initial] ? opts.initial : (panels[0] ? panels[0].id : null);
    if (first) open(first);
  }

  window.ZionConsole = {
    register: register,
    list: list,
    current: current,
    open: open,
    refresh: refresh,
    mount: mount
  };
})();
