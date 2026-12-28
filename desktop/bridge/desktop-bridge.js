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

  function withCallTimeout(promise, ms, message) {
    const limit = Math.max(1, Number(ms) || 0);
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(message || `Desktop bridge call timed out after ${limit}ms`)), limit);
      Promise.resolve(promise).then(
        value => { clearTimeout(timer); resolve(value); },
        error => { clearTimeout(timer); reject(error); }
      );
    });
  }

  function emit(channel, payload) {
    const map = listeners.get(channel);
    if (!map) return;
    for (const callback of map.values()) {
      try { callback(payload); } catch (error) { console.error('[hermesDesktop]', error); }
    }
  }

  // Backend events: subscribe to Tauri's live `hermex-event` channel, with a drain poll fallback
  // for builds where the event plugin is not wired into the global API.
  function dispatchBackendEvent(event) {
    if (!event || typeof event.channel !== 'string') return;
    emit(event.channel, event.payload);
  }
  let liveEventsAttached = false;
  function attachLiveEvents() {
    if (liveEventsAttached) return;
    const tauri = window.__TAURI__;
    const listen = tauri && tauri.event && tauri.event.listen;
    if (typeof listen !== 'function') return;
    liveEventsAttached = true;
    try {
      Promise.resolve(listen('hermex-event', event => dispatchBackendEvent(event && event.payload)))
        .catch(() => { liveEventsAttached = false; });
    } catch {
      liveEventsAttached = false;
    }
  }
  const drainTimer = typeof setInterval === 'function' ? setInterval(() => {
    attachLiveEvents();
    // Once Tauri's event listener is attached there is no reason to poll the
    // bridge eight times a second; keep only a slow safety drain.
    if (liveEventsAttached) return;
    call('hermes:events:drain').then(events => {
      if (Array.isArray(events)) events.forEach(dispatchBackendEvent);
    }).catch(() => {});
  }, 800) : null;
  if (drainTimer && typeof drainTimer.unref === 'function') drainTimer.unref();

  // Collect renderer errors so the desktop can report exactly why a boot failed.
  window.__hermexErrors = window.__hermexErrors || [];
  const errorLogSeen = new Map();
  function reportError(kind, detail) {
    const message = String((detail && (detail.stack || detail.message)) || detail || 'unknown error');
    const now = Date.now();
    const dedupeKey = kind + '\n' + message.slice(0, 240);
    const previous = errorLogSeen.get(dedupeKey);
    errorLogSeen.set(dedupeKey, now);
    const repeat = previous !== undefined && now - previous < 60_000;
    if (!repeat) {
      window.__hermexErrors.push({ kind, message, at: new Date(now).toISOString() });
      if (window.__hermexErrors.length > 50) window.__hermexErrors.splice(0, window.__hermexErrors.length - 50);
      try { call('hermes:log-error', { kind, message, at: new Date(now).toISOString() }).catch(() => {}); } catch {}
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
      return;
    }
    // Keep the in-memory ring accurate for diagnostics without rewriting the log every render.
    const tail = window.__hermexErrors[window.__hermexErrors.length - 1];
    if (tail && tail.kind === kind && tail.message.slice(0, 200) === message.slice(0, 200)) {
      tail.repeats = (tail.repeats || 1) + 1;
    }
  }
  window.addEventListener('error', event => reportError('error', event.error || (event.message + ' @ ' + event.filename + ':' + event.lineno)));
  window.addEventListener('unhandledrejection', event => reportError('rejection', event.reason));

  // Renderer liveness heartbeat. The native watchdog reloads the webview if this interval stops
  // (JS main thread wedged) and records the stall in desktop-bridge.log / desktop-heartbeat.json.
  const sendHeartbeat = () => {
    try {
      call('hermes:health:heartbeat', {
        at: Date.now(),
        phase: (typeof document !== 'undefined' && document.visibilityState) || 'visible',
        errors: (window.__hermexErrors && window.__hermexErrors.length) || 0
      }).catch(() => {});
    } catch {}
  };
  sendHeartbeat();
  const heartbeatTimer = typeof setInterval === 'function' ? setInterval(sendHeartbeat, 2000) : null;
  if (heartbeatTimer && typeof heartbeatTimer.unref === 'function') heartbeatTimer.unref();
  if (typeof document !== 'undefined' && typeof document.addEventListener === 'function') {
    document.addEventListener('visibilitychange', sendHeartbeat);
  }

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
    error: null, fakeMode: false, message: 'Hermex is ready', phase: 'runtime.ready',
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
    getVersion: async () => {
      try {
        return await call('hermes:app:version');
      } catch {
        return {
          version: '1.1.1',
          appVersion: '1.1.1',
          clientVersion: '1.1.1',
          backendVersion: '1.1.1',
          branding: 'Hermex by Zeryn Agents',
          channel: 'stable',
          electronVersion: '',
          nodeVersion: '',
          platform: 'windows',
          hermesRoot: '',
          updateMechanism: 'external',
          distribution: 'desktop-app',
          source: 'local',
          singleBinary: true
        };
      }
    },
    getConnectionConfig: async () => loadConnectionConfig(),
    saveConnectionConfig: async payload => saveLocalConnectionConfig(payload),
    applyConnectionConfig: async payload => saveLocalConnectionConfig(payload),
    testConnectionConfig: async payload => {
      const mode = payload && payload.mode;
      if (mode === 'ssh') {
        try {
          const result = await call('hermes:ssh:probe', payload);
          const ok = Boolean(result && result.ok);
          return {
            ok,
            reachable: ok,
            message: (result && (result.message || result.error)) || (ok ? 'SSH target reachable.' : 'SSH target unreachable.'),
            version: (result && result.version) || null,
            flavor: (result && result.flavor) || normalizeSshFlavor(payload && payload.sshRemoteFlavor),
            home: (result && result.home) || '',
            models: [],
          };
        } catch (error) {
          return { ok: false, reachable: false, message: String(error && error.message ? error.message : error), models: [] };
        }
      }
      return {
        ok: !payload || !mode || mode === 'local',
        reachable: !payload || !mode || mode === 'local',
        message: !payload || !mode || mode === 'local'
          ? 'Local Hermex backend is active.'
          : 'Only local and SSH connections are handled by the embedded profile.',
        models: [],
      };
    },
    probeConnectionConfig: async remoteUrl => ({ authMode: 'unknown', baseUrl: remoteUrl, error: 'Remote connection probing is unavailable for the embedded local profile.', providers: [], reachable: false, version: null }),
    sshConfigHosts: async () => ({ hosts: [] }),
    sshResolveHost: async () => ({ hostname: null, identityFile: null, port: null, user: null }),
    sanitizeWorkspaceCwd: async cwd => ({ cwd: cwd || '', sanitized: false }),
    normalizePreviewTarget: async () => null,
    fetchLinkTitle: async () => '',
    getPathForFile: () => '',
    stopFindInPage: async () => undefined,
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
      get: async () => ({ name: 'default', display_name: 'Hermex' }),
      remember: async () => ({ profile: null }),
      importConnections: async () => ({ ok: true }),
      rememberConnection: async () => ({ ok: true }),
      set: async () => ({ ok: true })
    },
    themes: { fetchMarketplace: async id => ({ displayName: id, extensionId: id, themes: [] }), searchMarketplace: async () => [] },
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
    // The embedded profile serves only This computer. Never answer a request scoped to a saved
    // remote connection with local data: the renderer would attach local profiles/sessions to
    // that remote's sidebar group (local agents under remote).
    const connectionId =
      typeof (request && request.connectionId) === 'string' ? request.connectionId.trim() : '';
    if (connectionId && connectionId !== 'local') {
      const pathOnly = path.split('?')[0];
      // Hermex: never ask a connected remote Hermes backend for its official Hermes update state
      // (that pulls official Hermes releases/notifications). Backend updates are managed by
      // Hermex Desktop releases instead.
      if (pathOnly === '/api/hermes/update/check') {
        return {
          install_method: 'standalone',
          current_version: '',
          version: '',
          latest_version: '',
          behind: 0,
          update_available: false,
          applyable: false,
          can_apply: false,
          channel_selectable: false,
          channel: 'stable',
          update_command: null,
          message: 'Official Hermes backend update checks are disabled in Hermex; update Hermex Desktop instead.',
          commits_behind: 0,
          commits: [],
        };
      }
      if (pathOnly === '/api/hermes/update/active-work') {
        return { active_work: [], count: 0 };
      }
      if (pathOnly === '/api/hermes/update' || pathOnly.startsWith('/api/hermes/update/')) {
        throw new Error('Official Hermes backend updates are disabled in Hermex; update Hermex Desktop instead.');
      }
      const entry = registryEntryFor(connectionId);
      if (entry && entry.kind === 'ssh') {
        const remoteStarted = Date.now();
        const requestTimeoutMs = Math.min(Math.max(Number(request.timeoutMs) || 15000, 1000), 20000);
        const remoteResult = await withCallTimeout(call('hermes:remote:api', Object.assign({}, request, {
          connection: entry,
          connectionId,
          profile: request.profile,
          timeoutMs: requestTimeoutMs
        })), requestTimeoutMs + 1500, `Remote API request timed out after ${requestTimeoutMs}ms`);
        const remoteElapsed = Date.now() - remoteStarted;
        if (remoteElapsed >= 1000) {
          try {
            call('hermes:log-error', { kind: 'slow-api', message: JSON.stringify({ path, connectionId, durationMs: remoteElapsed }) }).catch(() => {});
          } catch {}
        }
        if (remoteResult && remoteResult.hermesIpc === 'ok') {
          return normalizeApiValue(path, remoteResult.value);
        }
        if (remoteResult && remoteResult.hermesIpc === 'not-found') {
          const method = (request.method || 'GET').toUpperCase();
          if (method === 'GET' || method === 'HEAD') {
            const fallback = emptyApiValue(path);
            if (fallback !== undefined) return fallback;
          }
        }
        throw new Error((remoteResult && remoteResult.message) || 'Remote API transport unavailable');
      }
      // Unknown/non-SSH connection: never answer with local profiles or sessions.
      if (path.split('?')[0] === '/api/profiles') {
        return { profiles: [], unfinished_deletes: [] };
      }
      const fallback = emptyApiValue(path);
      if (fallback !== undefined) return fallback;
      throw new Error('That saved connection is not available in this Hermex Desktop build.');
    }
    const apiStarted = Date.now();
    const localTimeoutMs = Math.min(Math.max(Number(request.timeoutMs) || 60000, 1000), 120000);
    const result = await withCallTimeout(call('hermes:api', request), localTimeoutMs + 1000, `Local API request timed out after ${localTimeoutMs}ms`);
    const elapsed = Date.now() - apiStarted;
    if (elapsed >= 1000) {
      try {
        call('hermes:log-error', { kind: 'slow-api', message: JSON.stringify({ path, connectionId, durationMs: elapsed }) }).catch(() => {});
      } catch {}
    }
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
  existingHooks.onPreviewFileChanged = callback => on('preview-file-changed', callback);
  existingHooks.onWindowStateChanged = callback => on('window-state-changed', callback);
  existingHooks.onExternalOpenFailed = callback => on('external-open-failed', callback);
  existingHooks.onDeepLink = callback => on('hermes:deep-link', callback);
  existingHooks.onClosePreviewRequested = callback => on('close-preview-requested', callback);
  existingHooks.onNotificationActivate = callback => on('notification-activate', callback);
  existingHooks.onNotificationAction = callback => on('notification-action', callback);
  existingHooks.onOpenUpdatesRequested = callback => on('open-updates-requested', callback);
  existingHooks.onOpenFolderRequested = callback => on('open-folder-requested', callback);
  existingHooks.onUndoShortcut = callback => on('undo-shortcut', callback);
  existingHooks.onF12Shortcut = callback => on('f12-shortcut', callback);
  existingHooks.onBackendExit = callback => on('backend-exit', callback);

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
    sshRemoteFlavor: 'auto',
  });
  const loadConnectionConfig = () => {
    let saved = {};
    try {
      const raw = localStorage.getItem(connectionConfigKey);
      if (raw) saved = JSON.parse(raw) || {};
    } catch {}
    return Object.assign(defaultConnectionConfig(), saved, { mode: saved && saved.mode === 'ssh' ? 'ssh' : 'local' });
  };
  const normalizeSshFlavor = value => (value === 'hermes' || value === 'hermex' ? value : 'auto');
  const saveLocalConnectionConfig = payload => {
    const mode = payload && typeof payload === 'object' && payload.mode ? payload.mode : 'local';
    if (mode !== 'local' && mode !== 'ssh') {
      throw new Error('Only local and SSH connections are handled by the embedded profile; use a URL connection for remote dashboards.');
    }
    const current = loadConnectionConfig();
    const next = Object.assign(current, {
      mode: mode === 'ssh' ? 'ssh' : 'local',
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
      sshRemoteFlavor: normalizeSshFlavor(payload && payload.sshRemoteFlavor !== undefined ? payload.sshRemoteFlavor : current.sshRemoteFlavor),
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
      try { await call('hermes:remote:disconnect', { connectionId: id }); } catch {}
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
    test: async id => {
      const registry = loadConnectionsRegistry();
      const entry = registry.connections.find(item => item.id === id);
      if (id === 'local' || (entry && entry.kind === 'local')) {
        return { ok: true, reachable: true, message: 'Local Hermex backend is active.', models: [] };
      }
      if (entry && entry.kind === 'ssh') {
        let host = String(entry.host || '').trim();
        let user = String(entry.user || '').trim();
        let port = entry.port ?? null;
        const at = host.lastIndexOf('@');
        if (at >= 0) {
          user = host.slice(0, at);
          host = host.slice(at + 1);
        }
        const colon = host.lastIndexOf(':');
        if (colon > 0 && /^\d+$/.test(host.slice(colon + 1))) {
          port = Number(host.slice(colon + 1));
          host = host.slice(0, colon);
        }
        try {
          const result = await call('hermes:ssh:probe', {
            sshHost: host,
            sshUser: user,
            sshPort: port,
            sshKeyPath: entry.keyPath || '',
            sshRemoteHermesPath: entry.remoteHermesPath || '',
            sshRemoteFlavor: entry.remoteFlavor || entry.sshRemoteFlavor || 'auto'
          });
          const sshOk = Boolean(result && result.ok);
          const gatewayOnline = result && typeof result.gatewayOnline === 'boolean' ? result.gatewayOnline : sshOk;
          const ok = sshOk && gatewayOnline;
          const offlineState = result && result.gatewayState ? ` (state: ${result.gatewayState})` : '';
          const message = !sshOk
            ? ((result && (result.message || result.error)) || 'SSH target unreachable.')
            : gatewayOnline
              ? ((result && result.message) || 'SSH target reachable; gateway online.')
              : `SSH target reachable, but the Hermes gateway is offline${offlineState}.`;
          return {
            ok,
            reachable: ok,
            message,
            version: (result && result.version) || null,
            flavor: (result && result.flavor) || normalizeSshFlavor(entry.remoteFlavor || entry.sshRemoteFlavor),
            home: (result && result.home) || '',
            gatewayOnline,
            gatewayState: (result && result.gatewayState) || null,
            models: []
          };
        } catch (error) {
          return { ok: false, reachable: false, message: String(error && error.message ? error.message : error), models: [] };
        }
      }
      return {
        ok: false,
        reachable: false,
        message: entry
          ? 'Only local and SSH connections are available in this Hermex Desktop build.'
          : 'Only the embedded local connection is available.',
        models: []
      };
    },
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

  const stagedFiles = new Map();
  const pathBaseName = path => String(path || '').split(/[\\/]/).filter(Boolean).pop() || '';
  const bytesToBase64 = data => {
    const bytes = data instanceof Uint8Array ? data : new Uint8Array(data);
    let binary = '';
    const chunk = 0x8000;
    for (let i = 0; i < bytes.length; i += chunk) {
      binary += String.fromCharCode.apply(null, bytes.subarray(i, i + chunk));
    }
    return btoa(binary);
  };
  const TERMINAL_DATA = new Map();
  const TERMINAL_EXIT = new Map();
  const TERMINAL_REPLAY = new Map();
  const addSessionListener = (map, id, callback) => {
    if (typeof callback !== 'function') return () => undefined;
    if (!map.has(id)) map.set(id, new Set());
    const set = map.get(id);
    set.add(callback);
    return () => { set.delete(callback); if (!set.size) map.delete(id); };
  };
  on('terminal:data', event => {
    if (!event || !event.id) return;
    const set = TERMINAL_DATA.get(event.id);
    if (!set) {
      if (event.replay) TERMINAL_REPLAY.set(event.id, (TERMINAL_REPLAY.get(event.id) || '') + (event.data || ''));
      return;
    }
    for (const cb of set) {
      try { cb(event.data || '', { replay: !!event.replay }); } catch (error) { console.error('[hermesDesktop]', error); }
    }
  });
  on('terminal:exit', event => {
    if (!event || !event.id) return;
    const set = TERMINAL_EXIT.get(event.id);
    if (!set) return;
    for (const cb of set) {
      try { cb({ code: event.code ?? null, signal: event.signal ?? null }); } catch (error) { console.error('[hermesDesktop]', error); }
    }
  });
  const terminalBridge = {
    attach: id => call('hermes:terminal:attach', { id }),
    cwd: id => call('hermes:terminal:cwd', { id }),
    dispose: id => call('hermes:terminal:dispose', { id }),
    detach: async () => true,
    closeSaved: async () => false,
    onState: () => () => undefined,
    list: async () => [],
    create: async () => ({ ok: false, id: null }),
    start: options => call('hermes:terminal:start', options || {}),
    write: (id, data) => call('hermes:terminal:write', { id, data: String(data ?? '') }),
    resize: (id, size) => call('hermes:terminal:resize', { id, cols: size?.cols ?? 80, rows: size?.rows ?? 24 }),
    close: id => call('hermes:terminal:dispose', { id }),
    onData: (id, callback) => {
      const remove = addSessionListener(TERMINAL_DATA, id, callback);
      const replay = TERMINAL_REPLAY.get(id);
      if (replay) {
        TERMINAL_REPLAY.delete(id);
        try { callback(replay, { replay: true }); } catch (error) { console.error('[hermesDesktop]', error); }
      }
      return remove;
    },
    onExit: (id, callback) => addSessionListener(TERMINAL_EXIT, id, callback)
  };

  const minimizeToTrayListeners = new Set();
  const minimizeToTrayStatus = () => {
    let enabled = false;
    try { enabled = localStorage.getItem('hermex.minimizeToTray') === '1'; } catch {}
    return { enabled, available: false };
  };
  const minimizeToTray = {
    get: async () => minimizeToTrayStatus(),
    set: async enabled => {
      try { localStorage.setItem('hermex.minimizeToTray', enabled ? '1' : '0'); } catch {}
      const status = minimizeToTrayStatus();
      for (const cb of [...minimizeToTrayListeners]) { try { cb(status); } catch {} }
      return status;
    },
    onChanged: callback => {
      if (typeof callback === 'function') minimizeToTrayListeners.add(callback);
      return () => minimizeToTrayListeners.delete(callback);
    }
  };
  const preparedJournalKey = 'hermes.desktop.preparedSubmissions.v1';
  const readPreparedJournal = () => {
    try {
      const parsed = JSON.parse(localStorage.getItem(preparedJournalKey) || '{}');
      return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : {};
    } catch {
      return {};
    }
  };
  const writePreparedJournal = journal => {
    try { localStorage.setItem(preparedJournalKey, JSON.stringify(journal)); } catch {}
  };

  const gapStubs = {
    minimizeToTray,
    revealLogs: () => call('hermes:logs:reveal'),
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
    getGatewayFileStreamUrl: payload => call('hermes:files:gateway-stream-url', payload || {}),
    getPluginWsUrl: async () => null,
    getStagedFileForAttach: path => stagedFiles.get(path),
    getStagedFileDisplayName: path => {
      const known = stagedFiles.get(path);
      return known && known.displayName ? known.displayName : undefined;
    },
    getStagedMediaMime: path => {
      const known = stagedFiles.get(path);
      return known && typeof known.mime === 'string' && /^(audio|video)\//.test(known.mime) ? known.mime : '';
    },
    stageFileForAttach: async file => {
      if (!file) return '';
      const path = typeof file.path === 'string' ? file.path : '';
      if (path) {
        stagedFiles.set(path, { install_id: 'desktop', path, profile_home: '', displayName: file.name || pathBaseName(path), mime: file.type || '' });
        return path;
      }
      const bytes = file.arrayBuffer ? new Uint8Array(await file.arrayBuffer()) : new Uint8Array(file.data || []);
      const stagedPath = await call('hermes:files:stage', {
        name: file.name || 'attachment',
        mime: file.type || undefined,
        dataBase64: bytesToBase64(bytes)
      });
      if (stagedPath) {
        stagedFiles.set(stagedPath, { install_id: 'desktop', path: stagedPath, profile_home: '', displayName: file.name || pathBaseName(stagedPath), mime: file.type || '' });
      }
      return stagedPath || '';
    },
    preparedSubmissions: {
      list: async () => [],
      read: async () => JSON.stringify(readPreparedJournal()),
      update: async (key, entry) => {
        const journal = readPreparedJournal();
        if (entry === null || entry === undefined) delete journal[key];
        else journal[key] = String(entry);
        writePreparedJournal(journal);
      },
      compareAndSet: async (key, expected, entry) => {
        const journal = readPreparedJournal();
        const current = Object.prototype.hasOwnProperty.call(journal, key) ? journal[key] : null;
        if (current !== expected) return { applied: false, current };
        if (entry === null || entry === undefined) delete journal[key];
        else journal[key] = String(entry);
        writePreparedJournal(journal);
        return { applied: true, current: entry === null || entry === undefined ? null : String(entry) };
      },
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
    watchPreviewFile: (url, options) => call('hermes:shell:watch-preview-file', { url, options }),
    stopPreviewFileWatch: id => call('hermes:shell:stop-preview-watch', { id }),
    onPreviewFileChanged: callback => on('preview-file-changed', callback),
    readFileDataUrl: filePath => call('hermes:files:read-data-url', { path: filePath }),
    readFileDataUrlForAttach: filePath => call('hermes:files:read-data-url-attach', { path: filePath }),
    readFileText: (filePath, options) => call('hermes:files:read-text', { path: filePath, full: !!(options && options.full) }),
    saveGatewayFile: payload => call('hermes:files:save-gateway-file', payload || {}),
    saveImageFromUrl: url => call('hermes:shell:save-image-from-url', { url }),
    saveImageBuffer: async (data, ext, name) => {
      const result = await call('hermes:files:save-image-buffer', {
        dataBase64: bytesToBase64(data),
        ext: ext || 'png',
        name: name || 'image'
      });
      return result && result.path ? result.path : '';
    },
    saveTextFileAs: request => call('hermes:files:save-text-as', request || {}),
    savePastedText: text => call('hermes:files:save-pasted-text', { text }),
    desktopPluginsRoot: () => call('hermes:files:desktop-plugins-root'),
    adoptDesktopHalf: payload => call('hermes:plugin:adopt', payload || {}),
    installDesktopPlugin: payload => call('hermes:plugin:install', payload || {}),
    removeDesktopPlugin: payload => call('hermes:plugin:remove', payload || {}),
    reconcileDesktopPlugins: async () => {
      const report = await call('hermes:plugin:reconcile');
      return (report && report.published) || [];
    },
    reconcileDesktopPluginsReport: () => call('hermes:plugin:reconcile'),
    probePluginRepo: payload => call('hermes:plugin:probe', payload || {}),
    pluginFiles: {
      read: async () => '',
      list: async () => [],
      request: (pluginId, labels) => call('hermes:plugin-files:request', { pluginId, labels }),
      grants: pluginId => call('hermes:plugin-files:grants', { pluginId }),
      revoke: (pluginId, folderId) => call('hermes:plugin-files:revoke', { pluginId, folderId }),
      op: (pluginId, request) => call('hermes:plugin-files:op', { pluginId, request }),
      onChanged: callback => on('plugin-files:changed', callback)
    },
    terminal: terminalBridge,
    git: {
      status: async () => ({ ok: false, branch: null, changes: [] }),
      root: path => call('hermes:shell:git-root', { path })
    },
    gitRoot: path => call('hermes:shell:git-root', { path }),
    openSessionInTerminal: async () => false,
    openSessionWindow: async () => ({ ok: false }),
    openDir: path => call('hermes:shell:open-dir', { path }),
    revealPath: path => call('hermes:shell:reveal-path', { path }),
    selectPaths: options => call('hermes:files:select-paths', options || {}),
    selectSavePath: options => call('hermes:files:select-save-path', options || {}),
    onContextMenuSpellcheck: unsubscribe,
    contextMenuCopyImage: async () => false,
    contextMenuEdit: async () => false,
    contextMenuGuestAddWord: async () => false,
    contextMenuSpellcheck: async () => false,
    resolveFavicon: url => call('hermes:shell:resolve-favicon', { url }),
    requestMicrophoneAccess: () => call('hermes:shell:request-microphone-access'),
    fetchLinkTitle: url => call('hermes:shell:fetch-link-title', { url }),
    normalizePreviewTarget: (target, baseDir) => call('hermes:shell:normalize-preview-target', { target, baseDir }),
    sanitizeWorkspaceCwd: cwd => call('hermes:shell:sanitize-workspace-cwd', { cwd }),
    setKeepAwake: async () => ({ ok: false }),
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
      apply: async () => ({ ok: false, manual: true, command: 'hermex update', message: 'Run `hermex update` to update this installation.' }),
      check: () => call('hermes:updates:check'),
      onProgress: unsubscribe,
      onStatus: unsubscribe,
      setChannel: async () => { throw new Error('Update channels require a source checkout.'); },
      getPrestage: async () => ({ enabled: false, supported: false }),
      setPrestage: async () => ({ enabled: false, supported: false })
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
      open: async () => ({ ok: false, error: 'HUD windows require the Electron desktop shell.' }),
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
      open: async () => ({ ok: false, error: 'Overlay windows require the Electron desktop shell.' }),
      close: async () => ({ ok: true }),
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
    getRecentLogs: () => call('hermes:logs:recent'),
    takeCrashRecoveryNotices: safeArray,
    launchId: 'hermex-desktop-local',
    userDevice: (() => {
      const fallbackDescriptor = () => {
        const ua = (typeof navigator !== 'undefined' && (navigator.userAgent || navigator.platform)) || '';
        const os = /Win/i.test(ua) ? 'windows' : /Mac/i.test(ua) ? 'macos' : 'linux';
        return {
          device_id: 'hermex-desktop-local', os, os_version: '', arch: '', hostname: '', username: '',
          home: '', shell: '', shell_available: false, cwd: '', temp_dir: '', computer_use: false
        };
      };
      const fallbackState = { defaultMode: 'unset', agents: {}, descriptor: fallbackDescriptor() };
      const bridgeCall = async (channel, payload) => {
        let result = null;
        try {
          result = await call(channel, payload || {});
        } catch (error) {
          const message = String((error && (error.message || error)) || 'user-device bridge unavailable');
          if (channel === 'hermes:user-device:state') return fallbackState;
          if (channel === 'hermes:user-device:set-mode' || channel === 'hermes:user-device:forget-agent') return fallbackState;
          return { ok: false, code: 4400, message };
        }
        if (result === null || result === undefined) {
          if (channel === 'hermes:user-device:state') return fallbackState;
          if (channel === 'hermes:user-device:set-mode' || channel === 'hermes:user-device:forget-agent') return fallbackState;
          return { ok: false, code: 4400, message: 'user-device bridge returned no result' };
        }
        return result;
      };
      return {
        state: () => bridgeCall('hermes:user-device:state', {}),
        setMode: (agent, mode, displayedTarget) => bridgeCall('hermes:user-device:set-mode', { agent, mode, displayedTarget }),
        forgetAgent: (agent, renamedTo) => bridgeCall('hermes:user-device:forget-agent', { agent, renamedTo }),
        authorize: (params, agent, consented) => bridgeCall('hermes:user-device:authorize', { params, agent, consented: Boolean(consented) }),
        exec: (params, agent) => bridgeCall('hermes:user-device:exec', { params, agent }),
        cancel: (params, agent) => bridgeCall('hermes:user-device:cancel', { params, agent }),
        release: (params, agent) => bridgeCall('hermes:user-device:release', { params, agent }),
        onChanged: callback => {
          // Settings are read on demand; broadcast on a light poll so a second window/setting change is seen.
          const timer = setInterval(() => {
            bridgeCall('hermes:user-device:state', {}).then(state => {
              try { callback(state); } catch {}
            });
          }, 5000);
          if (timer && typeof timer.unref === 'function') timer.unref();
          return () => clearInterval(timer);
        }
      };
    })(),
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
    logsRoot: () => call('hermes:files:logs-root'),
    notifySupported: () => call('hermes:notify:supported'),
    openPreviewInBrowser: url => call('hermes:open-external', { url }).then(() => undefined),
    readClipboard: async () => {
      try {
        const value = await call('hermes:clipboard:read');
        if (typeof value === 'string' && value.length) return value;
      } catch {}
      try {
        if (typeof navigator !== 'undefined' && navigator.clipboard?.readText) {
          return await navigator.clipboard.readText();
        }
      } catch {}
      return '';
    },
    rootDir: () => call('hermes:files:root-dir'),
    readDir: path => call('hermes:files:read-dir', { path }),
    renamePath: (path, newName) => call('hermes:files:rename', { path, newName }),
    trashPath: path => call('hermes:files:trash', { path }),
    watchDirectory: dir => call('hermes:shell:watch-directory', { dir }),
    writeTextFile: (path, content) => call('hermes:files:write-text', { path, content }),
    saveClipboardImage: () => call('hermes:clipboard:save-image'),
    reportRendererError: noopVoid,
    signalDeepLinkReady: () => call('hermes:deep-link-ready'),
    setActiveConnectionRoute: async () => ({ ok: true }),
    revalidateConnection: async () => ({ ok: false }),
    relayOwnerId: async () => '',
    setPreviewShortcutActive: noopVoid,
    transferSource: '',
    profile: { downloadArchive: async () => ({ ok: false, error: 'Profile archive export is managed by the Hermex CLI.' }) }
  };

  const registryEntryFor = connectionId => {
    const id = typeof connectionId === 'string' ? connectionId.trim() : '';
    if (!id || id === 'local') return null;
    try {
      const registry = loadConnectionsRegistry();
      return registry.connections.find(row => row && row.id === id) || null;
    } catch {
      return null;
    }
  };
  const primaryRegistryEntry = () => {
    try {
      return registryEntryFor(loadConnectionsRegistry().primary);
    } catch {
      return null;
    }
  };
  const remoteConnectionDescriptor = (info, entry, profile, freshWsUrl) => {
    const host = String((entry && entry.host) || (info && info.remoteHost) || entry?.id || 'remote');
    const user = String((entry && entry.user) || '').trim();
    const port = entry && entry.port ? Number(entry.port) : null;
    const remoteHost = user ? `${user}@${host}` : host;
    const localGatewayPort = info && info.localGatewayPort;
    const wsUrl = freshWsUrl || (localGatewayPort ? `ws://127.0.0.1:${localGatewayPort}/api/ws` : '');
    return {
      authMode: 'token',
      baseUrl: info && info.baseUrl ? info.baseUrl : '',
      connectionId: (entry && entry.id) || info?.connectionId || 'remote',
      customWindowControls: true,
      isFullscreen: false,
      isMaximized: false,
      isMinimized: false,
      isVisible: true,
      logs: [],
      mode: 'remote',
      nativeChrome: true,
      nativeOverlayWidth: 0,
      profile: (profile || info?.profile || (entry && entry.remoteProfile) || 'default'),
      registryScoped: true,
      remoteHost,
      remoteIdentity: host,
      remoteKind: 'ssh',
      sharedPrimary: false,
      sharedRemote: Boolean(profile && info?.profile && profile !== info.profile),
      source: 'settings',
      ssh: port ? { port } : {},
      token: (info && info.token) || '',
      windowButtonPosition: null,
      wsUrl,
      ...(entry && entry.label ? { label: entry.label } : {}),
    };
  };
  let agentRosterCached = null;
  let agentRosterCachedAt = 0;
  let agentRosterInflight = null;
  const hermesDesktopBase = Object.assign(window.hermesDesktop || {}, {
    __hermexTauri: true,
    glassSupported: false,
    translucencySupported: false,
    localModelsEnabled: false,
    assumeFreshInstall: false,
    localSkin: null,
    launchId: undefined,
    remoteOnlyBackend: false,
    getEmbedHostOrigin: async () => 'http://tauri.localhost',
    getConnectionTarget: async () => null,
    onAgentRosterChanged: () => () => undefined,
    onRemoteLogout: () => () => undefined,
    setPreviewSelectAllActive: () => undefined,
    onPreviewSelectAll: () => () => undefined,
    getAgentRoster: () => {
      if (agentRosterCached && Date.now() - agentRosterCachedAt < 5000) {
        return Promise.resolve(agentRosterCached);
      }
      if (agentRosterInflight) return agentRosterInflight;
      agentRosterInflight = (async () => {
      let profiles = [];
      try {
        const response = await apiStub({ path: '/api/profiles', method: 'GET' });
        if (response && Array.isArray(response.profiles)) {
          profiles = response.profiles;
        }
      } catch {}
      const byName = new Map();
      for (const row of profiles) {
        if (row && typeof row.name === 'string' && row.name) {
          byName.set(row.name, row);
        }
      }
      const names = Array.from(byName.keys());
      if (!names.includes('default')) names.unshift('default');
      const agents = names.map(name => {
        const meta = byName.get(name) || {};
        const profileMetadata = {};
        if (typeof meta.display_name === 'string' && meta.display_name) profileMetadata.display_name = meta.display_name;
        if (typeof meta.bot_title === 'string' && meta.bot_title) profileMetadata.title = meta.bot_title;
        return {
          connectionId: 'local',
          connectionKind: 'local',
          connectionLabel: 'This computer',
          handle: name,
          profile: name,
          targetProfile: name,
          ...(Object.keys(profileMetadata).length ? { profileMetadata } : {})
        };
      });
      const sources = [{ connectionId: 'local', kind: 'local', label: 'This computer', reachable: true }];
      const remoteAgents = [];
      let registry = null;
      try { registry = loadConnectionsRegistry(); } catch {}
      for (const entry of (registry && Array.isArray(registry.connections) ? registry.connections : [])) {
        if (!entry || entry.kind !== 'ssh') continue;
        const label = entry.label || entry.name || ((entry.user ? `${entry.user}@` : '') + (entry.host || entry.id));
        try {
          const result = await withCallTimeout(
            call('hermes:remote:roster', { connection: entry, connectionId: entry.id }),
            Math.min(Math.max(Number(entry.rosterTimeoutMs) || 10000, 1000), 15000),
            'Remote profile roster timed out'
          );
          const remoteProfiles = result && Array.isArray(result.profiles) ? result.profiles : [];
          sources.push({ connectionId: entry.id, kind: 'ssh', label, reachable: true });
          for (const row of remoteProfiles) {
            const name = row && typeof row.name === 'string' ? row.name.trim() : '';
            if (!name) continue;
            const profileMetadata = {};
            if (typeof row.display_name === 'string' && row.display_name) profileMetadata.display_name = row.display_name;
            if (typeof row.bot_title === 'string' && row.bot_title) profileMetadata.title = row.bot_title;
            remoteAgents.push({
              connectionId: entry.id,
              connectionKind: 'ssh',
              connectionLabel: label,
              handle: name,
              profile: name,
              targetProfile: name,
              ...(Object.keys(profileMetadata).length ? { profileMetadata } : {})
            });
          }
        } catch (error) {
          sources.push({
            connectionId: entry.id,
            kind: 'ssh',
            label,
            reachable: false,
            error: String((error && (error.message || error)) || 'Remote connection failed')
          });
        }
      }
      return {
        primaryConnectionId: (registry && registry.primary) || 'local',
        sources,
        agents: [...agents, ...remoteAgents]
      };
      })().then(result => {
        agentRosterCached = result;
        agentRosterCachedAt = Date.now();
        return result;
      }).finally(() => {
        agentRosterInflight = null;
      });
      return agentRosterInflight;
    },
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
      getDefaultProjectDir: async () => {
        try {
          const native = await call('hermes:setting:defaultProjectDir:get');
          if (native && typeof native === 'object' && 'dir' in native) return native;
        } catch {}
        return { defaultLabel: 'Server workspace', dir: localStorage.getItem('hermex.defaultProjectDir'), resolvedCwd: '' };
      },
      setDefaultProjectDir: async dir => {
        const value = dir?.trim() || null;
        if (value) localStorage.setItem('hermex.defaultProjectDir', value);
        else localStorage.removeItem('hermex.defaultProjectDir');
        try {
          const native = await call('hermes:setting:defaultProjectDir:set', { dir: value });
          if (native && typeof native === 'object' && 'dir' in native) return native;
        } catch {}
        return { ok: true, dir: value };
      },
      pickDefaultProjectDir: async () => {
        try {
          const picked = await call('hermes:files:select-paths', {
            title: 'Choose default project directory',
            defaultPath: localStorage.getItem('hermex.defaultProjectDir') || undefined,
            directories: true,
            multiple: false
          });
          const dir = Array.isArray(picked) && typeof picked[0] === 'string' ? picked[0] : null;
          return { canceled: !dir, dir };
        } catch {
          return { canceled: true, dir: null };
        }
      }
    },
    takeCrashRecoveryNotices: async () => [],
    getSecretStorageEncryption: async () => ({ on: false }),
    writeClipboard: async text => {
      const value = String(text ?? '');
      try {
        if (await call('hermes:clipboard:write', { text: value })) return true;
      } catch {}
      try {
        if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
          await navigator.clipboard.writeText(value);
          return true;
        }
      } catch {}
      return false;
    },
    notifySupported: () => call('hermes:notify:supported'),
    getPathForFile: file => (file && typeof file.path === 'string' ? file.path : ''),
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
    getConnection: async (profile, opts) => {
      const entry = primaryRegistryEntry();
      if (entry && entry.kind === 'ssh') {
        const info = await call('hermes:remote:connection', { connection: entry, connectionId: entry.id, profile });
        let freshWsUrl = '';
        try {
          const minted = await call('hermes:remote:ws-url', { connection: entry, connectionId: entry.id, profile });
          if (minted && minted.wsUrl) freshWsUrl = minted.wsUrl;
        } catch {}
        return remoteConnectionDescriptor(info, entry, profile, freshWsUrl);
      }
      return call('hermes:connection', { profile, opts });
    },
    getConnectionFor: async payload => {
      const requestedId = payload && typeof payload.connectionId === 'string' ? payload.connectionId.trim() : '';
      const entry = registryEntryFor(requestedId);
      if (entry && entry.kind === 'ssh') {
        const profile = payload && payload.profile;
        const info = await call('hermes:remote:connection', { connection: entry, connectionId: entry.id, profile });
        let freshWsUrl = '';
        try {
          const minted = await call('hermes:remote:ws-url', { connection: entry, connectionId: entry.id, profile });
          if (minted && minted.wsUrl) freshWsUrl = minted.wsUrl;
        } catch {}
        return remoteConnectionDescriptor(info, entry, profile, freshWsUrl);
      }
      if (requestedId && requestedId !== 'local' && !entry) {
        throw new Error(`No connection with id "${requestedId}"`);
      }
      return call('hermes:connection:for', payload);
    },
    getGatewayWsUrl: async (profile, options) => {
      const entry = primaryRegistryEntry();
      if (entry && entry.kind === 'ssh') {
        return call('hermes:remote:ws-url', { connection: entry, connectionId: entry.id, profile });
      }
      return call('hermes:gateway:ws-url', { profile, options });
    },
    getGatewayWsUrlFor: async payload => {
      const entry = registryEntryFor(payload && payload.connectionId);
      if (entry && entry.kind === 'ssh') {
        return call('hermes:remote:ws-url', { connection: entry, connectionId: entry.id, profile: payload && payload.profile });
      }
      return call('hermes:gateway:ws-url-for', payload);
    },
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
