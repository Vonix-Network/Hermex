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

  // Minimal renderer bootstrap/cloud/profile/update stubs adapted from upstream
  // BROWSER_BRIDGE_STUBS (apps/desktop/src/lib/browser-bridge-stubs.ts) so the app shell can boot
  // without Electron-main-only capabilities. Real backend wiring replaces these channel by channel.
  const readyBootProgress = () => ({
    error: null, fakeMode: false, message: 'Hermes is ready', phase: 'runtime.ready',
    progress: 100, running: false, timestamp: Date.now()
  });
  const readyBootstrapState = () => ({
    active: false, bundled: false, completedAt: Date.now(), error: null, log: [], manifest: null,
    setupChoice: null, stages: {}, startedAt: null, unsupportedPlatform: null
  });
  const unsupported = feature => new Error(`${feature} is not available in the Hermex desktop preview yet`);
  const presenceStub = {
    get: async () => ({ system: false, idleSeconds: null, locked: false, suspended: false, seq: 0, sampledAt: Date.now() }),
    onChange: () => () => undefined
  };
  const bootstrapStubs = {
    getBootProgress: async () => readyBootProgress(),
    getBootstrapState: async () => readyBootstrapState(),
    probeLocalBackend: async () => ({ ok: false, error: 'Hermex backend service not wired yet' }),
    continueBootstrapLocal: async () => ({ ok: true }),
    resetBootstrap: async () => ({ ok: true }),
    repairBootstrap: async () => ({ ok: true }),
    cancelBootstrap: async () => ({ cancelled: false, ok: true }),
    getRemoteDisplayReason: async () => 'Hermex desktop uses the bundled local backend',
    getMachineProfile: async () => ({ platform: 'windows', hostname: 'localhost' }),
    getVersion: async () => ({ version: '1.0.7', backendVersion: '1.0.7' }),
    getConnectionConfig: async () => loadConnectionConfig(),
    saveConnectionConfig: async payload => saveLocalConnectionConfig(payload),
    applyConnectionConfig: async payload => saveLocalConnectionConfig(payload),
    testConnectionConfig: async payload => ({
      ok: !payload || !payload.mode || payload.mode === 'local',
      reachable: !payload || !payload.mode || payload.mode === 'local',
      message: !payload || !payload.mode || payload.mode === 'local'
        ? 'Local Hermex backend is active.'
        : 'Remote and SSH connections are not available in Hermex desktop yet.',
      models: [],
    }),
    probeConnectionConfig: async remoteUrl => ({ authMode: 'unknown', baseUrl: remoteUrl, error: 'Remote connection probing is not available in Hermex desktop yet', providers: [], reachable: false, version: null }),
    sshConfigHosts: async () => ({ hosts: [] }),
    sshResolveHost: async () => ({ hostname: null, identityFile: null, port: null, user: null }),
    sanitizeWorkspaceCwd: async cwd => ({ cwd: cwd || '', sanitized: false }),
    normalizePreviewTarget: async () => null,
    fetchLinkTitle: async () => '',
    getPathForFile: () => '',
    stopFindInPage: async () => undefined,
    revealLogs: async () => ({ error: 'Native log reveal is not available in this preview', ok: false, path: '' }),
    openWindow: async () => ({ ok: true }),
    openSessionWindow: async () => ({ ok: true }),
    openSessionInTerminal: async () => ({ ok: true }),
    openBrowserWindow: async () => ({ ok: true }),
    cloud: {
      agentSignIn: async dashboardUrl => ({ baseUrl: dashboardUrl, connected: false }),
      cancelLogin: async () => ({ cancelled: false }),
      discover: async () => ({ agents: [] }),
      login: async () => ({ ok: false, portalBaseUrl: '', signedIn: false }),
      loginUrl: async () => ({ url: null }),
      logout: async () => ({ ok: true, portalBaseUrl: '', signedIn: false }),
      status: async () => ({ portalBaseUrl: '', signedIn: false })
    },
    profile: {
      getDefault: async () => null,
      setDefault: async () => ({ ok: true }),
      onDefaultChanged: () => () => undefined,
      get: async () => ({ name: 'default', display_name: 'Hermes' }),
      remember: async () => ({ profile: null }),
      importConnections: async () => ({ ok: true }),
      rememberConnection: async () => ({ ok: true }),
      set: async () => ({ ok: true })
    },
    themes: { fetchMarketplace: async id => ({ displayName: id, extensionId: id, themes: [] }), searchMarketplace: async () => [] },
    updates: {
      apply: async () => ({ command: 'hermex updater', manual: true, message: 'Updates are managed by the Hermex updater', ok: false }),
      check: async () => ({ message: 'Updates are managed by the Hermex updater', reason: 'desktop-preview', supported: false }),
      onProgress: () => () => undefined, onStatus: () => () => undefined,
      setChannel: async () => ({ ok: false }), getPrestage: async () => ({ enabled: false }), setPrestage: async () => ({ ok: false })
    },
    updateHold: { quit: async () => ({ ok: false }), recheck: async () => ({ ok: false }), startAnyway: async () => ({ ok: false }) },
    uninstall: {
      openAppsSettings: async () => undefined,
      run: async () => ({ error: 'Run the Hermex uninstaller', ok: false }),
      summary: async () => ({ agent_installed: true, code_removal_allowed: false, gui_installed: true, hermes_home: '', native_removal_instructions: null, packaged_app_paths: [], platform: 'windows', source_built_artifacts: [], userdata_dir: '', userdata_exists: true })
    }
  };
  const normalizeCustomEndpoint = endpoint => {
    if (!endpoint || typeof endpoint !== 'object') return endpoint;
    return {
      ...endpoint,
      models: Array.isArray(endpoint.models) ? endpoint.models : [],
      model_details: Array.isArray(endpoint.model_details) ? endpoint.model_details : [],
    };
  };

  const normalizeSessionRows = sessions => (Array.isArray(sessions) ? sessions : [])
    .filter(session => session && typeof session === 'object' && typeof session.id === 'string' && session.id.length > 0)
    .map(session => ({
      ...session,
      title: typeof session.title === 'string' ? session.title : '',
      profile: typeof session.profile === 'string' ? session.profile : 'default',
      model: typeof session.model === 'string' ? session.model : '',
      cwd: typeof session.cwd === 'string' ? session.cwd : null,
      archived: Boolean(session.archived),
      ended_at: session.ended_at === undefined ? null : session.ended_at,
      input_tokens: typeof session.input_tokens === 'number' ? session.input_tokens : 0,
      output_tokens: typeof session.output_tokens === 'number' ? session.output_tokens : 0,
      message_count: typeof session.message_count === 'number' ? session.message_count : 0,
    }));

  const normalizeApiValue = (path, value) => {
    if (path.startsWith('/api/skills') && value && !Array.isArray(value) && Array.isArray(value.skills)) {
      return value.skills;
    }
    if (path.startsWith('/api/tools/toolsets') && value && !Array.isArray(value) && Array.isArray(value.toolsets)) {
      return value.toolsets;
    }
    if (path.startsWith('/api/profiles/sessions/sidebar') && value && typeof value === 'object') {
      for (const slice of ['recents', 'cron', 'messaging']) {
        const entry = value[slice] && typeof value[slice] === 'object' ? value[slice] : {};
        entry.sessions = normalizeSessionRows(entry.sessions);
        value[slice] = entry;
      }
      if (!Array.isArray(value.errors)) value.errors = [];
      return value;
    }
    if (path.startsWith('/api/profiles/sessions') && value && typeof value === 'object' && !path.includes('/pull-requests')) {
      if ('sessions' in value || path.startsWith('/api/profiles/sessions?')) {
        value.sessions = normalizeSessionRows(value.sessions);
        if (typeof value.total !== 'number') value.total = value.sessions.length;
        if (typeof value.offset !== 'number') value.offset = 0;
        if (typeof value.has_more !== 'boolean') value.has_more = false;
      }
      return value;
    }
    if (path.startsWith('/api/providers/custom-endpoints') && value && typeof value === 'object') {
      if (Array.isArray(value.endpoints)) value.endpoints = value.endpoints.map(normalizeCustomEndpoint);
      if (value.endpoint) value.endpoint = normalizeCustomEndpoint(value.endpoint);
      if (Array.isArray(value.models) || 'reachable' in value || 'model_details' in value) {
        if (!Array.isArray(value.models)) value.models = [];
        if (!Array.isArray(value.model_details)) value.model_details = [];
      }
    }
    if (path.startsWith('/api/sessions') && value && typeof value === 'object' && Array.isArray(value.sessions)) {
      value.sessions = normalizeSessionRows(value.sessions);
    }
    return value;
  };

  const emptyApiValue = path => {
    if (path.startsWith('/api/profiles/sessions/sidebar')) {
      return { recents: { sessions: [] }, cron: { sessions: [] }, messaging: { sessions: [] }, errors: [] };
    }
    if (path.startsWith('/api/profiles/sessions/pull-requests')) {
      return { pull_requests: {}, scanned: [] };
    }
    if (path.startsWith('/api/profiles/sessions')) {
      return { sessions: [], total: 0, offset: 0, limit: 40, has_more: false };
    }
    if (path.startsWith('/api/profiles/sessions')) {
      return { sessions: [], total: 0, offset: 0, limit: 40, has_more: false };
    }
    if (path.startsWith('/api/profiles')) return { profiles: [], unfinished_deletes: [] };
    if (path.startsWith('/api/sessions/search')) return { results: [] };
    if (path.startsWith('/api/sessions')) return { sessions: [], total: 0 };
    if (path.startsWith('/api/tools/terminal/backends')) return { backends: [] };
    if (path.startsWith('/api/tools/toolsets')) return [];
    if (path.startsWith('/api/config')) return { issues: [] };
    if (path.startsWith('/api/skills')) return [];
    if (path.startsWith('/api/cron/jobs')) {
      return path.includes('/runs') ? { runs: [] } : [];
    }
    if (path.startsWith('/api/cron/delivery-targets')) return { targets: [] };
    if (path.startsWith('/api/cron')) return { jobs: [] };
    if (path.startsWith('/api/logs')) return { file: '', lines: [] };
    if (path.startsWith('/api/analytics/usage')) {
      return {
        by_model: [], daily: [], period_days: 30,
        skills: { summary: { distinct_skills_used: 0, total_skill_actions: 0, total_skill_edits: 0, total_skill_loads: 0 }, top_skills: [] },
        tools: [],
        totals: { total_actual_cost: 0, total_api_calls: null, total_cache_read: null, total_estimated_cost: 0, total_input: null, total_output: null, total_reasoning: null, total_sessions: 0 }
      };
    }
    if (path.startsWith('/api/model/options')) return { providers: [], model: null, provider: null };
    if (path.startsWith('/api/model/info')) return { provider: null, model: null, context_window: null };
    if (path.startsWith('/api/model/auxiliary')) return { tasks: {} };
    if (path.startsWith('/api/providers/custom-endpoints/validate')) {
      return {
        ok: false,
        reachable: false,
        message: 'Custom endpoint validation is not available in this build.',
        models: [],
        model_details: [],
        resolved_base_url: '',
      };
    }
    if (path.startsWith('/api/providers/custom-endpoints')) {
      return { current: { base_url: '', model: '', provider: '' }, endpoints: [] };
    }
    if (path.startsWith('/api/providers/oauth')) return { providers: [] };
    return {};
  };
  const apiStub = async request => {
    const path = (request && request.path) || '';
    const result = await call('hermes:api', request);
    if (result && result.hermesIpc === 'ok') {
      if (result.value === null || result.value === undefined) return emptyApiValue(path);
      return normalizeApiValue(path, result.value);
    }
    if (result && result.hermesIpc === 'not-found') return emptyApiValue(path);
    throw new Error((result && result.message) || 'API transport unavailable');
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
    'onFoundInPage', 'onOpenFindBarRequested', 'onBootProgress'
  ];
  const eventStub = () => () => undefined;
  const existingHooks = {};
  for (const name of eventHooks) existingHooks[name] = eventStub;

  const makeStubNamespace = name => {
    const leaf = String(name).split('.').pop() || '';
    const eventLike = /^(on[A-Z]|subscribe$|listen$|watch$)/.test(leaf);
    const callable = function () {
      return eventLike ? () => undefined : Promise.resolve(undefined);
    };
    return new Proxy(callable, {
      get(target, prop) {
        if (prop === 'then') return undefined;
        if (prop === Symbol.toPrimitive) return () => `[hermesDesktop stub ${name}]`;
        if (prop in target) return target[prop];
        const child = makeStubNamespace(name + '.' + String(prop));
        target[prop] = child;
        return child;
      }
    });
  };
  const connectionConfigKey = 'hermex.connectionConfig';
  const defaultConnectionConfig = () => ({
    envOverride: false,
    mode: 'local',
    profile: null,
    remoteAuthMode: 'oauth',
    remoteOauthConnected: false,
    remoteTokenPreview: null,
    remoteTokenSet: false,
    secureTokenStorage: false,
    remoteTokenPlainText: false,
    remoteUrl: '',
    cloudOrg: '',
    sshHost: '',
    sshUser: '',
    sshPort: null,
    sshKeyPath: '',
    sshRemoteHermesPath: '',
    sshRemoteProfile: '',
  });
  const loadConnectionConfig = () => {
    let saved = {};
    try {
      const raw = localStorage.getItem(connectionConfigKey);
      if (raw) saved = JSON.parse(raw) || {};
    } catch {}
    return Object.assign(defaultConnectionConfig(), saved, { mode: 'local' });
  };
  const saveLocalConnectionConfig = payload => {
    const mode = payload && typeof payload === 'object' && payload.mode ? payload.mode : 'local';
    if (mode !== 'local') {
      throw new Error('Remote and SSH connections are not available in Hermex desktop yet');
    }
    const current = loadConnectionConfig();
    const next = Object.assign(current, {
      mode: 'local',
      profile: payload && payload.profile !== undefined ? payload.profile : current.profile,
      remoteAuthMode: (payload && payload.remoteAuthMode) || current.remoteAuthMode,
      remoteUrl: (payload && payload.remoteUrl) || '',
      cloudOrg: (payload && payload.cloudOrg) || '',
      sshHost: (payload && payload.sshHost) || '',
      sshUser: (payload && payload.sshUser) || '',
      sshPort: payload && payload.sshPort !== undefined ? payload.sshPort : null,
      sshKeyPath: (payload && payload.sshKeyPath) || '',
      sshRemoteHermesPath: (payload && payload.sshRemoteHermesPath) || '',
      sshRemoteProfile: (payload && payload.sshRemoteProfile) || '',
      envOverride: false,
    });
    try { localStorage.setItem(connectionConfigKey, JSON.stringify(next)); } catch {}
    return next;
  };

  const hermesDesktopBase = Object.assign(window.hermesDesktop || {}, {
    __hermexTauri: true,
    glassSupported: false,
    translucencySupported: false,
    localModelsEnabled: false,
    assumeFreshInstall: false,
    localSkin: null,
    launchId: undefined,
    getEmbedHostOrigin: async () => 'http://tauri.localhost',
    getAgentRoster: async () => ({
      primaryConnectionId: 'local',
      sources: [{ connectionId: 'local', label: 'This computer', kind: 'local', reachable: true }],
      agents: []
    }),
    zoom: {
      get: async () => ({ level: 0, percent: 100 }),
      factor: () => 1,
      setPercent: async () => undefined,
      onChanged: () => () => undefined
    },
    // Windows preload does not expose screenshot capture (darwin only); our lazy Proxy must not
    // make it truthy or the composer screenshot hook registers listeners and then calls non-functions.
    screenshot: undefined,
    // Tauri shell has no background login/gateway service (closed app exits by design). Keep this
    // explicitly undefined so the autostart offer hook skips instead of using a lazy stub.
    gatewayService: undefined,
    quickEntry: {
      getSettings: async () => ({ enabled: false }),
      setSettings: async () => ({ ok: true }),
      submit: async () => ({ ok: false }),
      ackSubmit: () => undefined,
      dismiss: () => undefined,
      listWindows: async () => [],
      captureWindow: async () => null,
      releaseWindow: async () => undefined,
      pushState: () => undefined,
      onState: () => () => undefined,
      onSubmit: () => () => undefined
    },
    getProfileRoutes: async () => ({}),
    windowRelay: { send: () => undefined, onMessage: () => () => undefined },
    uiPreferences,
    ...existingHooks,
    ...bootstrapStubs,
    presence: presenceStub,
    api: apiStub,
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
    // Upstream preload send-style methods return void (sync). Returning a Promise here would be
    // stored as a React effect cleanup and called as a function on unmount.
    setNativeTheme: () => undefined,
    setTitleBarTheme: () => undefined,
    windowControls: {
      custom: true,
      minimize: () => call('hermes:window-control', 'minimize'),
      toggleMaximize: () => call('hermes:window-control', 'toggle-maximize'),
      close: () => call('hermes:window-control', 'close')
    },
    __hermex: { call, on, emit }
  });
  // Any preload capability not yet mapped becomes a safe lazy stub namespace instead of
  // throwing a TypeError during renderer boot. Mapped channels above remain authoritative.
  window.hermesDesktop = new Proxy(hermesDesktopBase, {
    get(target, prop, receiver) {
      if (Object.prototype.hasOwnProperty.call(target, prop)) {
        return Reflect.get(target, prop, receiver);
      }
      const stub = makeStubNamespace(String(prop));
      target[prop] = stub;
      return stub;
    }
  });

  // Frameless window drag support: Electron hit-tests `-webkit-app-region: drag`; WebView2 does not,
  // so mirror the upstream titlebar drag regions (computed app-region + portal/classic titlebar
  // elements + the 6px top edge/rail top strip) onto Tauri start_dragging.
  const interactiveSelector = 'button, a, input, textarea, select, [role="button"], [contenteditable="true"], [data-window-controls], [data-no-drag]';
  const isDragRegion = target => {
    if (!(target instanceof Element)) return false;
    let node = target;
    while (node && node !== document.documentElement) {
      const cls = typeof node.className === 'string' ? node.className : '';
      if (cls.includes('[-webkit-app-region:no-drag]')) return false;
      if (cls.includes('[-webkit-app-region:drag]')) return true;
      const cs = getComputedStyle(node);
      const region = cs.webkitAppRegion || cs.getPropertyValue('-webkit-app-region') || cs.getPropertyValue('app-region');
      if (region) return String(region).trim() === 'drag';
      node = node.parentElement;
    }
    const el = target;
    if (el.closest('[data-window-controls], [data-titlebar-tools], .portal-session-tab-title, .portal-session-tab, .portal-nav-header, [data-slot="global-nav"], [data-slot="portal-session-tab"]')) {
      return !el.closest(interactiveSelector);
    }
    const rect = el.getBoundingClientRect();
    if (rect.top <= 8 || (rect.left <= 320 && rect.top <= 80 && el.closest('[data-shell="portal"]'))) {
      return !el.closest(interactiveSelector);
    }
    return false;
  };
  document.addEventListener('pointerdown', event => {
    if (event.button !== 0 || event.isPrimary === false) return;
    if (!isDragRegion(event.target)) return;
    event.preventDefault();
    call('hermes:window-control', 'start-dragging').catch(() => {});
  }, true);
  document.addEventListener('dblclick', event => {
    if (!isDragRegion(event.target)) return;
    event.preventDefault();
    call('hermes:window-control', 'toggle-maximize').catch(() => {});
  }, true);
})();
