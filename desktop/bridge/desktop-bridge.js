// Hermex desktop compatibility bridge for the upstream Hermes React renderer.
// Injected before the renderer bundle. It exposes the same `window.hermesDesktop` shape the
// upstream Electron preload provides, initially routing calls through one Tauri command
// (`hermes_bridge`). Channels are expanded/mapped as the port lands; the authoritative channel
// inventory is docs/DESKTOP-IPC-INVENTORY.md.
(function () {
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

  window.hermesDesktop = Object.assign(window.hermesDesktop || {}, {
    __hermexTauri: true,
    glassSupported: false,
    translucencySupported: false,
    localModelsEnabled: false,
    assumeFreshInstall: false,
    getConnection: (profile, opts) => call('hermes:connection', { profile, opts }),
    getConnectionFor: payload => call('hermes:connection:for', payload),
    getGatewayWsUrl: (profile, options) => call('hermes:gateway:ws-url', { profile, options }),
    getGatewayWsUrlFor: payload => call('hermes:gateway:ws-url-for', payload),
    openExternal: url => call('hermes:open-external', { url }),
    notify: payload => call('hermes:notify', payload),
    logLine: line => { console.log(line); },
    windowControls: {
      custom: false,
      minimize: () => call('hermes:window-control', 'minimize'),
      toggleMaximize: () => call('hermes:window-control', 'toggle-maximize'),
      close: () => call('hermes:window-control', 'close')
    },
    __hermex: { call, on, emit }
  });
})();
