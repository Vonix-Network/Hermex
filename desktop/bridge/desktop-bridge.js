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

  // Collect renderer errors so the desktop can report exactly why a boot failed.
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
    getVersion: async () => ({ version: '1.0.8', backendVersion: '1.0.8' }),
    getConnectionConfig: async () => loadConnectionConfig(),
    saveConnectionConfig: async payload => saveLocalConnectionConfig(payload),
    applyConnectionConfig: async payload => saveLocalConnectionConfig(payload),
    testConnectionConfig: async payload => ({
      ok: !payload || !payload.mode || payload.mode === 'local',
      reachable: !payload || !payload.mode || payload.mode === 'local',
      message: !payload || !payload.mode || payload.mode === 'local'
        ? 'Local Hermex backend is active.'
        : 'Remote and SSH connections are not supported for the embedded local profile.',
      models: [],
    }),
    probeConnectionConfig: async remoteUrl => ({ authMode: 'unknown', baseUrl: remoteUrl, error: 'Remote connection probing is unavailable for the embedded local profile.', providers: [], reachable: false, version: null }),
    sshConfigHosts: async () => ({ hosts: [] }),
    sshResolveHost: async () => ({ hostname: null, identityFile: null, port: null, user: null }),
    sanitizeWorkspaceCwd: async cwd => ({ cwd: cwd || '', sanitized: false }),
    normalizePreviewTarget: async () => null,
    fetchLinkTitle: async () => '',
    getPathForFile: () => '',
    stopFindInPage: async () => undefined,
    revealLogs: async () => ({ error: 'Native log reveal is unavailable in this environment.', ok: false, path: '' }),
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
      status: async () => ({ portalBaseUrl: '', signedIn: false }),
      machines: async () => ({ machines: [] })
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
      check: async () => ({ message: 'Hermex updates are managed by the automatic updater; in-app update checks are not wired.', reason: 'local', supported: false }),
      onProgress: () => () => undefined, onStatus: () => () => undefined,
      setChannel: async () => ({ ok: false }), getPrestage: async () => ({ enabled: false }), setPrestage: async () => ({ ok: false }),
      ackPendingRun: async () => ({ ok: true }), onPendingRun: () => () => undefined, takePendingRun: async () => null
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
    const route = path.split('?')[0];
    if (route === '/api/skills' && value && !Array.isArray(value) && Array.isArray(value.skills)) {
      return value.skills;
    }
    if (route === '/api/tools/toolsets' && value && !Array.isArray(value) && Array.isArray(value.toolsets)) {
      return value.toolsets;
    }
    if (route === '/api/profiles/sessions/sidebar' && value && typeof value === 'object') {
      for (const slice of ['recents', 'cron', 'messaging']) {
        const entry = value[slice] && typeof value[slice] === 'object' ? value[slice] : {};
        entry.sessions = normalizeSessionRows(entry.sessions);
        value[slice] = entry;
      }
      if (!Array.isArray(value.errors)) value.errors = [];
      return value;
    }
    if (route === '/api/profiles/sessions' && value && typeof value === 'object') {
      value.sessions = normalizeSessionRows(value.sessions);
      if (typeof value.total !== 'number') value.total = value.sessions.length;
      if (typeof value.offset !== 'number') value.offset = 0;
      if (typeof value.limit !== 'number') value.limit = 40;
      if (typeof value.has_more !== 'boolean') value.has_more = false;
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
    path = path.split('?')[0];
    if (path === '/api/profiles/sessions/sidebar') {
      return { recents: { sessions: [] }, cron: { sessions: [] }, messaging: { sessions: [] }, errors: [] };
    }
    if (path === '/api/profiles/sessions/pull-requests') {
      return { pull_requests: {}, scanned: [] };
    }
    if (path === '/api/profiles/sessions') {
      return { sessions: [], total: 0, offset: 0, limit: 40, has_more: false };
    }
    if (path === '/api/profiles') return { profiles: [], unfinished_deletes: [] };
    if (path.startsWith('/api/sessions/search')) return { results: [] };
    if (path === '/api/sessions') return { sessions: [], total: 0 };
    if (path.startsWith('/api/tools/terminal/backends')) return { backends: [] };
    if (path === '/api/tools/toolsets') return [];
    if (path === '/api/config/issues') return { issues: [] };
    if (path === '/api/skills') return [];
    if (path === '/api/skills/hub/official') return { skills: [] };
    if (path === '/api/skills/hub/updates') return { updates: [] };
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
        message: 'Custom endpoint validation is unavailable until the local backend endpoint responds.',
        models: [],
        model_details: [],
        resolved_base_url: '',
      };
    }
    if (path === '/api/providers/custom-endpoints') {
      return { current: { base_url: '', model: '', provider: '' }, endpoints: [] };
    }
    if (path === '/api/providers/oauth') return { providers: [] };
    return undefined;
  };
  const apiStub = async request => {
    const path = (request && request.path) || '';
    const result = await call('hermes:api', request);
    if (result && result.hermesIpc === 'ok') {
      return normalizeApiValue(path, result.value);
    }
    if (result && result.hermesIpc === 'not-found') {
      const method = (request.method || 'GET').toUpperCase();
      if (method === 'GET' || method === 'HEAD' ||
          (method === 'POST' && ['/api/providers/custom-endpoints/validate', '/api/profiles/sessions/pull-requests'].includes(path.split('?')[0]))) {
        const fallback = emptyApiValue(path);
        if (fallback !== undefined) return fallback;
      }
    }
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
      throw new Error('Remote and SSH connections are not supported for the embedded local profile.');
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


  // Explicit typed bridge surface for desktop integrations that do not exist in the embedded
  // local profile. Returning upstream-shaped values (arrays/objects/void/unsubscribe) keeps the
  // upstream renderer 1:1 and avoids undefined property/type failures.
  const safeArray = async () => [];
  const noopAsync = async () => undefined;
  const noopVoid = () => undefined;
  const unsubscribe = () => () => undefined;
  const connectionsKey = 'hermex.connections';
  const defaultConnectionsRegistry = () => ({
    connections: [{ id: 'local', name: 'This computer', kind: 'local', label: 'This computer', reachable: true, isPrimary: true }],
    primary: 'local',
    launchMode: 'primary',
    lastUsed: 'local'
  });
  const loadConnectionsRegistry = () => {
    try {
      const saved = JSON.parse(localStorage.getItem(connectionsKey) || 'null');
      if (saved && typeof saved === 'object' && Array.isArray(saved.connections)) {
        return Object.assign(defaultConnectionsRegistry(), saved);
      }
    } catch {}
    return defaultConnectionsRegistry();
  };
  const connectionListeners = new Set();
  const saveConnectionsRegistry = registry => {
    try { localStorage.setItem(connectionsKey, JSON.stringify(registry)); } catch {}
    for (const listener of [...connectionListeners]) {
      try { listener({ connectionId: registry.primary || 'local', reason: 'saved' }); } catch {}
    }
    return registry;
  };
  const connectionsBridge = {
    list: async () => loadConnectionsRegistry(),
    save: async payload => {
      const registry = loadConnectionsRegistry();
      const id = payload?.id || payload?.connectionId || `conn-${registry.connections.length + 1}`;
      const existing = registry.connections.find(entry => entry.id === id);
      const saved = Object.assign(existing || {}, payload || {}, { id });
      if (!existing) registry.connections.push(saved);
      if (saved.kind === 'local') registry.primary = id;
      saveConnectionsRegistry(registry);
      return { ok: true, connection: saved, registry };
    },
    remove: async id => {
      const registry = loadConnectionsRegistry();
      registry.connections = registry.connections.filter(entry => entry.id !== id || entry.kind === 'local');
      if (!registry.connections.some(entry => entry.id === registry.primary)) registry.primary = 'local';
      saveConnectionsRegistry(registry);
      return { ok: true, registry };
    },
    setPrimary: async id => {
      const registry = loadConnectionsRegistry();
      if (registry.connections.some(entry => entry.id === id)) registry.primary = id;
      saveConnectionsRegistry(registry);
      return { ok: true, registry };
    },
    setLaunchMode: async mode => {
      const registry = loadConnectionsRegistry();
      registry.launchMode = mode === 'last-used' ? 'last-used' : 'primary';
      saveConnectionsRegistry(registry);
      return { ok: true, registry };
    },
    setLastUsed: async id => {
      const registry = loadConnectionsRegistry();
      registry.lastUsed = id;
      saveConnectionsRegistry(registry);
      return { ok: true, registry };
    },
    test: async id => ({ ok: id === 'local', reachable: id === 'local', message: id === 'local' ? 'Local Hermex backend is active.' : 'Only the embedded local connection is available.', models: [] }),
    updateManaged: async () => ({ ok: false, reason: 'local-only', message: 'Managed remote updates are not applicable to this local installation.' }),
    updateAll: async () => ({
      ok: true,
      results: loadConnectionsRegistry().connections.map(entry => ({
        id: entry.id,
        connectionId: entry.id,
        ok: true,
        status: 'up-to-date',
        message: 'Hermex uses its packaged automatic updater.'
      }))
    }),
    onChanged: callback => {
      if (typeof callback === 'function') connectionListeners.add(callback);
      return () => connectionListeners.delete(callback);
    }
  };

  const gapStubs = {
    connections: connectionsBridge,
    gatewayService: {
      get: async () => ({ enabled: false, supported: false, running: false, state: 'embedded' }),
      set: async () => ({ ok: false, error: 'Hermex Desktop runs the gateway inside the app while it is open.' }),
      onChanged: unsubscribe
    },
    cloud: {
      agentSignIn: async baseUrl => ({ baseUrl, connected: false }),
      cancelLogin: async () => ({ cancelled: false }),
      discover: async () => ({ agents: [] }),
      login: async () => ({ ok: false, portalBaseUrl: '', signedIn: false }),
      loginUrl: async () => ({ url: null }),
      logout: async () => ({ ok: true, portalBaseUrl: '', signedIn: false }),
      status: async () => ({ portalBaseUrl: '', signedIn: false }),
      machines: async () => ({ machines: [] })
    },
    chatOnboarding: { size: noopVoid },
    getOnBattery: async () => false,
    getSyncStatus: async () => null,
    getAudioWsUrl: async () => null,
    getGatewayFileStreamUrl: async () => '',
    getPluginWsUrl: async () => null,
    getStagedFileForAttach: async () => null,
    getStagedFileDisplayName: () => '',
    getStagedMediaMime: () => '',
    stageFileForAttach: async () => '',
    preparedSubmissions: {
      list: async () => [],
      read: async () => null,
      write: async () => ({ ok: false }),
      clear: async () => ({ ok: true })
    },
    dataUrlReadMax: { get: () => 10 * 1024 * 1024, set: noopVoid },
    capturePreview: async () => null,
    beginPreviewGuestActivity: async () => ({ ok: false }),
    endPreviewGuestActivity: async () => ({ ok: true }),
    executePreviewGuestScript: async () => null,
    setPreviewGuestHidden: async () => ({ ok: true }),
    reachPreviewUrl: async () => ({ ok: false, url: '' }),
    openBrowserWindow: async () => ({ ok: false, windowId: null }),
    openWindow: async () => ({ ok: false, windowId: null }),
    readWindowBelow: async () => null,
    watchPreviewFile: async filePath => ({ id: 'local-watch', path: typeof filePath === 'string' ? filePath : (filePath?.path || '') }),
    stopPreviewFileWatch: async () => false,
    onPreviewFileChanged: unsubscribe,
    readFileDataUrl: async () => '',
    readFileDataUrlForAttach: async () => '',
    saveGatewayFile: async () => ({ saved: false }),
    saveImageFromUrl: async () => false,
    saveImageBuffer: async () => false,
    saveTextFileAs: async () => false,
    savePastedText: async () => false,
    desktopPluginsRoot: async () => '',
    adoptDesktopHalf: async () => ({ published: [], refused: [] }),
    installDesktopPlugin: async () => ({ ok: false, error: 'Desktop plugins are managed by the local backend.' }),
    removeDesktopPlugin: async () => ({ ok: false, error: 'Desktop plugins are managed by the local backend.' }),
    reconcileDesktopPlugins: async () => [],
    reconcileDesktopPluginsReport: async () => ({ published: [], refused: [] }),
    probePluginRepo: async () => ({ ok: false, plugins: [] }),
    pluginFiles: { read: async () => '', list: async () => [] },
    terminal: {
      attach: async () => false,
      cwd: async () => null,
      dispose: async () => false,
      detach: async () => false,
      closeSaved: async () => false,
      onState: unsubscribe,
      list: async () => [],
      create: async () => ({ ok: false, id: null }),
      start: async () => { throw new Error('Terminal is unavailable for this local profile.'); },
      write: async () => false,
      resize: async () => false,
      close: async () => true,
      onData: unsubscribe,
      onExit: unsubscribe
    },
    git: {
      status: async () => ({ ok: false, branch: null, changes: [] }),
      root: async () => null
    },
    gitRoot: async () => null,
    openSessionInTerminal: async () => false,
    openSessionWindow: async () => ({ ok: false }),
    openDir: async () => false,
    revealPath: async () => ({ ok: false, error: 'Path reveal is unavailable in this environment.' }),
    selectPaths: safeArray,
    selectSavePath: async () => null,
    onContextMenuSpellcheck: unsubscribe,
    contextMenuCopyImage: async () => false,
    contextMenuEdit: async () => false,
    contextMenuGuestAddWord: async () => false,
    contextMenuSpellcheck: async () => false,
    resolveFavicon: async () => '',
    requestMicrophoneAccess: async () => false,
    setKeepAwake: async () => ({ ok: false }),
    minimizeToTray: { get: async () => ({ enabled: false, supported: false }), set: async () => ({ ok: false }), onChanged: unsubscribe },
    setTranslucency: async () => ({ ok: false }),
    relaunchApp: noopVoid,
    setDisableF12: noopVoid,
    setF12ShortcutActive: noopVoid,
    setArchiveUndoShortcutActive: noopVoid,
    onUndoShortcut: unsubscribe,
    onContextMenuSpellcheck: unsubscribe,
    claimAmbientCue: async () => false,
    freeTierChallenge: { run: async () => ({ ok: false, available: false }) },
    desktopMetrics: {
      setEnabled: async () => ({ ok: true }),
      ackRendererCrashes: async () => ({ ok: true }),
      takeRendererCrashes: safeArray
    },
    updates: {
      apply: async () => ({ ok: false, manual: true, command: 'hermex update', message: 'Hermex updates are managed by the automatic updater.' }),
      check: async () => ({ supported: true, ok: true, reason: 'local', message: 'Hermex updates are managed by the automatic updater.' }),
      onProgress: unsubscribe
    },
    updateHold: {
      quit: async () => ({ ok: false }),
      recheck: async () => ({ ok: false }),
      startAnyway: async () => ({ ok: false })
    },
    themes: {
      fetchMarketplace: async id => ({ displayName: id, extensionId: id, themes: [] }),
      searchMarketplace: safeArray
    },
    uninstall: {
      openAppsSettings: async () => undefined,
      run: async () => ({ ok: false, error: 'Use the Hermex uninstaller on this computer.' }),
      summary: async () => ({
        agent_installed: true,
        code_removal_allowed: false,
        gui_installed: true,
        hermes_home: '',
        native_removal_instructions: null,
        packaged_app_paths: [],
        platform: 'windows',
        source_built_artifacts: [],
        userdata_dir: '',
        userdata_exists: true
      })
    },
    hud: {
      open: async () => ({ ok: false }),
      close: async () => ({ ok: true }),
      beginMove: noopVoid,
      endMove: noopVoid,
      moveBy: noopVoid,
      setBounds: noopVoid,
      setFrost: noopVoid,
      setIgnoreMouse: noopVoid,
      setSession: noopVoid,
      setWorkspaceTransfer: noopVoid,
      resetLayout: noopVoid,
      onChanged: unsubscribe,
      onCursor: unsubscribe,
      onGameOverlay: unsubscribe,
      onGoto: unsubscribe,
      windowing: {
        clientPlacement: noopVoid,
        controlDrag: noopVoid,
        nativeDrag: noopVoid,
        solid: noopVoid,
        workspaceTransfer: noopVoid
      }
    },
    petOverlay: {
      open: async () => ({ ok: false }),
      close: async () => ({ ok: false }),
      setBounds: noopVoid,
      setIgnoreMouse: noopVoid,
      setFocusable: noopVoid,
      pushState: noopVoid,
      onState: unsubscribe,
      onComposerSubmit: unsubscribe,
      control: async () => ({ ok: false }),
      onControl: unsubscribe
    },
    mcpOauth: {
      list: safeArray,
      start: async () => ({ ok: false, url: null }),
      poll: async () => ({ ok: false, status: 'idle' })
    },
    getRecentLogs: async () => ({ lines: [], path: '' }),
    takeCrashRecoveryNotices: safeArray,
    launchId: 'hermex-desktop-local',
    userDevice: async () => ({}),
    recycleBackend: async () => ({ ok: false }),
    refreshServedProfile: async () => undefined,
    dropPreviewSigninsForProfile: noopVoid,
    syncPreviewSignins: noopVoid,
    migratePreviewSigninsForProfile: async () => ({ ok: true }),
    getSecretStorageEncryption: async () => ({ on: false }),
    setSecretStorageEncryption: async () => ({ on: false }),
    setActiveWork: noopVoid,
    wakeIndicator: { getState: async () => ({ active: false }), setState: noopVoid, onState: unsubscribe },
    clearProfileBackend: async () => ({ ok: false, error: 'Profile backend routing is local-only in Hermex Desktop.' }),
    confirmClearProfileBackend: async () => ({ ok: false }),
    confirmSetProfileBackend: async () => ({ ok: false }),
    setProfileBackend: async () => ({ ok: false, error: 'Profile backend routing is local-only in Hermex Desktop.' }),
    cloudSignInDone: noopVoid,
    requestCloudSignIn: async () => ({ ok: false, started: false }),
    takeCloudSignInRequest: async () => null,
    hudModifier: {
      getSettings: async () => ({ enabled: false }),
      onStatus: unsubscribe,
      openPermissionSettings: async () => undefined,
      setEnabled: async () => ({ ok: false })
    },
    logsRoot: async () => '',
    notifySupported: false,
    openPreviewInBrowser: async () => ({ ok: false }),
    readClipboard: async () => '',
    rootDir: async () => '',
    readDir: async () => [],
    renamePath: async () => ({ ok: false }),
    trashPath: async () => ({ ok: false }),
    watchDirectory: async () => ({ ok: false }),
    writeTextFile: async () => ({ ok: false }),
    saveClipboardImage: async () => false,
    reportRendererError: noopVoid,
    signalDeepLinkReady: noopVoid,
    setActiveConnectionRoute: async () => ({ ok: true }),
    revalidateConnection: async () => ({ ok: false }),
    relayOwnerId: '',
    setPreviewShortcutActive: noopVoid,
    transferSource: '',
    profile: { downloadArchive: async () => ({ ok: false, error: 'Profile archive export is managed by the Hermex CLI.' }) }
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
      setPercent: () => undefined,
      onChanged: () => () => undefined
    },
    // Windows preload does not expose screenshot capture (darwin only).
    screenshot: undefined,
    gatewayService: undefined,
    settings: {
      getDefaultProjectDir: async () => ({
        defaultLabel: 'Server workspace',
        dir: localStorage.getItem('hermex.defaultProjectDir'),
        resolvedCwd: ''
      }),
      setDefaultProjectDir: async dir => {
        const value = dir?.trim() || null;
        if (value) localStorage.setItem('hermex.defaultProjectDir', value);
        else localStorage.removeItem('hermex.defaultProjectDir');
        return { ok: true };
      },
      pickDefaultProjectDir: async () => ({ canceled: true, dir: null })
    },
    takeCrashRecoveryNotices: async () => [],
    getSecretStorageEncryption: async () => ({ on: false }),
    writeClipboard: text => navigator.clipboard.writeText(text),
    oauthLoginConnectionConfig: async () => ({ ok: false, baseUrl: '', connected: false, error: 'Remote sign-in is unavailable for the embedded local profile.' }),
    oauthLogoutConnectionConfig: async () => ({ ok: true, connected: false }),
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
    ...gapStubs,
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
  window.hermesDesktop = hermesDesktopBase;
  Object.assign(hermesDesktopBase.quickEntry, {
    onLateResult: () => () => undefined,
    onShown: () => () => undefined
  });
  Object.assign(hermesDesktopBase.mcpOauth, {
    cancel: async () => ({ ok: true }),
    listen: () => () => undefined,
    wait: async () => ({ ok: false, status: 'idle' })
  });
  Object.assign(hermesDesktopBase.preparedSubmissions, {
    compareAndSet: async () => ({ ok: false }),
    update: async () => ({ ok: false })
  });
  Object.assign(hermesDesktopBase.pluginFiles, {
    onChanged: () => () => undefined,
    revoke: async () => ({ ok: true })
  });
  Object.assign(hermesDesktopBase.updates, {
    ackPendingRun: async () => ({ ok: true }),
    onPendingRun: () => () => undefined,
    takePendingRun: async () => null
  });
  if (hermesDesktopBase.profile) {
    Object.assign(hermesDesktopBase.profile, { downloadArchive: async () => ({ ok: false, error: 'Profile archive export is managed by the Hermex CLI.' }) });
  }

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
