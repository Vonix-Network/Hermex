// Hermex desktop compatibility bridge for the upstream Hermes React renderer.
// Injected before the renderer bundle. It exposes the same `window.hermesDesktop` shape the
// upstream Electron preload provides, initially routing calls through one Tauri command
// (`hermes_bridge`). Channels are expanded/mapped as the port lands; the authoritative channel
// inventory is docs/DESKTOP-IPC-INVENTORY.md.
(function () {
  if (window.__hermexBridgeLoaded) return;
  window.__hermexBridgeLoaded = true;
  const invoke =
    (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) ||
    (window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke);
  let nextId = 1;
  const listeners = new Map();

  function call(channel, payload) {
    if (!invoke) return Promise.reject(new Error('Hermex desktop bridge unavailable'));
    return invoke('hermes_bridge', { channel, payload: payload === undefined ? null : payload });
  }

  function on(channel, callback) {
    const id = nextId++;
    if (!listeners.has(channel)) listeners.set(channel, new Map());
    listeners.get(channel).set(id, callback);
    return () => {
      const map = listeners.get(channel);
      if (map) map.delete(id);
    };
  }

  function emit(channel, payload) {
    const map = listeners.get(channel);
    if (!map) return;
    for (const callback of map.values()) {
      try { callback(payload); } catch (error) { console.error('[hermesDesktop]', error); }
    }
  }

  // Collect renderer errors so the preview can report exactly why a boot failed.
  window.__hermexErrors = window.__hermexErrors || [];
  function reportError(kind, detail) {
    const message = String((detail && (detail.stack || detail.message)) || detail || 'unknown error');
    const entry = { kind, message, at: new Date().toISOString() };
    window.__hermexErrors.push(entry);
    try { call('hermes:log-error', entry).catch(() => {}); } catch {}
    // Paint a small visible diagnostic strip under the upstream boot-failure screen so a
    // screenshot carries the real JS error without needing devtools.
    try {
      const paint = () => {
        if (document.getElementById('hermex-bridge-diagnostic')) return;
        const el = document.createElement('pre');
        el.id = 'hermex-bridge-diagnostic';
        el.style.cssText = 'position:fixed;left:8px;right:8px;bottom:8px;max-height:35vh;overflow:auto;z-index:2147483647;margin:0;padding:8px;background:#111;color:#ffb4b4;font:11px/1.35 ui-monospace,Consolas,monospace;border:1px solid #553333;border-radius:4px;white-space:pre-wrap';
        el.textContent = 'Hermex bridge diagnostic:\n' + window.__hermexErrors.slice(-3).map(e => e.kind + ': ' + e.message.slice(0, 1200)).join('\n');
        (document.body || document.documentElement).appendChild(el);
      };
      if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', paint, { once: true });
      else paint();
    } catch {}
  }
  window.addEventListener('error', event => reportError('error', event.error || (event.message + ' @ ' + event.filename + ':' + event.lineno)));
  window.addEventListener('unhandledrejection', event => reportError('rejection', event.reason));

  // The upstream entry catches boot errors and reports them via console.error -> showBootFailure.
  // Hook console.error so the exact error text/stack reaches the diagnostic strip + log file.
  const __origConsoleError = console.error.bind(console);
  console.error = (...args) => {
    try { __origConsoleError(...args); } catch {}
    try {
      const text = args.map(a => {
        if (a instanceof Error) return a.stack || a.message;
        if (typeof a === 'string') return a;
        try { return JSON.stringify(a); } catch { return String(a); }
      }).join(' ');
      reportError('console.error', text);
    } catch {}
  };
  try { document.documentElement.dataset.hermexBridge = 'loaded'; } catch {}
  try { call('hermes:log-error', { kind: 'bridge-loaded', message: 'desktop-bridge.js loaded href=' + location.href + ' invoke=' + (typeof invoke) }).catch(() => {}); } catch {}

  const uiPreferencesSnapshot = { exists: false, revision: 0, values: {}, generation: 'hermex-local' };
  const uiPreferences = {
    snapshot: uiPreferencesSnapshot,
    read: async () => {
      try {
        const raw = localStorage.getItem('hermex.uiPreferences');
        if (raw) return Object.assign({}, uiPreferencesSnapshot, JSON.parse(raw));
      } catch {}
      return uiPreferencesSnapshot;
    },
    write: async payload => {
      try {
        const values = (payload && payload.values) || {};
        localStorage.setItem('hermex.uiPreferences', JSON.stringify(Object.assign({}, uiPreferencesSnapshot, { exists: true, revision: Date.now(), values })));
      } catch {}
      return { ok: true };
    },
    onChanged: () => () => {}
  };

  // Upstream renderer modules call these preload event subscriptions during module init; provide
  // safe no-op unsubscribe hooks until each channel is wired to Rust/Tauri events.
  const eventHooks = [
    'onBrowserPopoutClosed', 'onContextMenuSpellcheck', 'onStreamWorkWake', 'onKeepAwakeOffer',
    'onF12Shortcut', 'onUndoShortcut', 'onClosePreviewRequested', 'onPreviewNav',
    'onOpenFolderRequested', 'onOpenUpdatesRequested', 'onDeepLink', 'onCloudSignInRequested',
    'onCloudSignedIn', 'onWindowStateChanged', 'onFocusSession', 'onNotificationAction',
    'onNotificationActivate', 'onExternalOpenFailed', 'onPreviewFileChanged', 'onBackendExit',
    'onConnectionApplied', 'onPowerResume', 'onBatteryChanged', 'onBootstrapEvent',
    'onFoundInPage', 'onOpenFindBarRequested'
  ];
  const eventStub = () => () => undefined;
  const existingHooks = {};
  for (const name of eventHooks) existingHooks[name] = eventStub;

  window.hermesDesktop = Object.assign(window.hermesDesktop || {}, {
    __hermexTauri: true,
    glassSupported: false,
    translucencySupported: false,
    localModelsEnabled: false,
    assumeFreshInstall: false,
    uiPreferences,
    ...existingHooks,
    getConnection: (profile, opts) => call('hermes:connection', { profile, opts }),
    getConnectionFor: payload => call('hermes:connection:for', payload),
    getGatewayWsUrl: (profile, options) => call('hermes:gateway:ws-url', { profile, options }),
    getGatewayWsUrlFor: payload => call('hermes:gateway:ws-url-for', payload),
    openExternal: url => call('hermes:open-external', { url }),
    notify: payload => call('hermes:notify', payload),
    logLine: line => {
      console.log(line);
      try { call('hermes:log-error', { kind: 'log', message: String(line) }).catch(() => {}); } catch {}
    },
    windowControls: {
      custom: false,
      minimize: () => call('hermes:window-control', 'minimize'),
      toggleMaximize: () => call('hermes:window-control', 'toggle-maximize'),
      close: () => call('hermes:window-control', 'close')
    },
    __hermex: { call, on, emit }
  });
})();
