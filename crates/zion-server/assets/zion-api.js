/* Zion console API layer.
 *
 * One place that talks to the server. Every panel goes through this module, so
 * three things hold everywhere instead of per panel:
 *
 *   1. A failure is a typed value, not an exception swallowed by a `.catch`.
 *      `ok()`/`fail()` means a panel can render the difference between "empty"
 *      and "could not read" without guessing.
 *   2. Every request carries the same headers and the same body cap discipline.
 *   3. Nothing here formats for display. Panels own their presentation; this
 *      module owns the contract.
 *
 * It also owns the shared state store: the session list, the tag catalog and the
 * active session id are read by more than one panel, so they live here and
 * notify subscribers instead of each panel polling independently.
 */
(function () {
  'use strict';

  var BASE = '';
  var JSON_HEADERS = { accept: 'application/json' };

  /* The server binds a non-loopback address only with auth required, so a LAN
     console has to present a bearer token. It is held in localStorage and is
     never rendered, logged, or echoed into an error message. */
  var TOKEN_KEY = 'zion_token';

  function token() {
    try { return window.localStorage.getItem(TOKEN_KEY) || ''; } catch (e) { return ''; }
  }

  function setToken(value) {
    try {
      if (value) window.localStorage.setItem(TOKEN_KEY, value);
      else window.localStorage.removeItem(TOKEN_KEY);
    } catch (e) { /* private mode: the session simply stays unauthenticated */ }
  }

  function hasToken() { return token().length > 0; }

  /* ------------------------------------------------------------------ *
   * result type
   * ------------------------------------------------------------------ */

  function ok(value, status) {
    return { ok: true, value: value, status: status || 200 };
  }

  function fail(message, status, code, reason) {
    return {
      ok: false,
      message: String(message || 'request failed'),
      status: status || 0,
      code: code || 'request_failed',
      reason: reason || null
    };
  }

  /* Parse an error body defensively: the server sends {error, code, reason}, but a
     proxy in front of it might send HTML, and a panel must still show something
     truthful rather than "[object Object]". */
  function readError(status, text) {
    if (!text) return fail('HTTP ' + status + ' with an empty body', status);
    var parsed = null;
    try { parsed = JSON.parse(text); } catch (e) { parsed = null; }
    if (parsed && typeof parsed === 'object') {
      var message = typeof parsed.error === 'string' ? parsed.error : 'HTTP ' + status;
      return fail(message, status, parsed.code, parsed.reason);
    }
    /* Not JSON: show a bounded prefix so a proxy error page is visible but does
       not flood the panel. */
    var clipped = text.replace(/\s+/g, ' ').slice(0, 200);
    return fail('HTTP ' + status + ': ' + clipped, status);
  }

  function request(method, path, body, options) {
    var opts = options || {};
    var headers = Object.assign({}, JSON_HEADERS, opts.headers || {});
    var bearer = token();
    if (bearer) headers.authorization = 'Bearer ' + bearer;
    var init = {
      method: method,
      headers: headers,
      cache: 'no-store',
      credentials: 'same-origin'
    };
    if (body !== undefined && body !== null) {
      init.headers['content-type'] = 'application/json';
      init.body = JSON.stringify(body);
    }
    if (opts.signal) init.signal = opts.signal;

    return fetch(BASE + path, init).then(function (response) {
      return response.text().then(function (text) {
        if (response.status === 401) {
          /* Distinct from a generic failure: the operator must supply a token,
             and retrying without one will never work. */
          return fail(
            'This server requires a token. Open the connection panel and paste it.',
            401,
            'unauthorized'
          );
        }
        if (!response.ok) return readError(response.status, text);
        if (!text) return fail('HTTP ' + response.status + ' with no body', response.status);
        try {
          return ok(JSON.parse(text), response.status);
        } catch (e) {
          return fail('HTTP ' + response.status + ' body was not JSON', response.status);
        }
      });
    }).catch(function (error) {
      if (error && error.name === 'AbortError') {
        return fail('request cancelled', 0, 'aborted');
      }
      return fail(error && error.message ? error.message : String(error), 0, 'network');
    });
  }

  function get(path, options) { return request('GET', path, null, options); }
  function post(path, body, options) { return request('POST', path, body || {}, options); }

  /* ------------------------------------------------------------------ *
   * endpoints — one function per route, so the shape lives in one place
   * ------------------------------------------------------------------ */

  var api = {
    /* Auth surface. The cookie carries the browser session; the token stays for
       automation. */
    setToken: setToken,
    hasToken: hasToken,
    clearToken: function () { setToken(''); },
    authStatus: function () { return get('/api/auth/status'); },
    authSetup: function (username, password) {
      return post('/api/auth/setup', { username: username, password: password });
    },
    authLogin: function (username, password) {
      return post('/api/auth/login', { username: username, password: password });
    },
    authLogout: function () { return post('/api/auth/logout', {}); },
    overview: function () { return get('/api/overview'); },
    config: function () { return get('/api/config'); },
    diagnostics: function () { return get('/api/diagnostics'); },
    models: function () { return get('/api/models'); },
    tools: function () { return get('/api/tools'); },
    harness: function () { return get('/api/harness'); },
    harnessLibrary: function () { return get('/api/harness/library'); },
    missions: function () { return get('/api/missions'); },
    agents: function () { return get('/api/agents'); },
    vision: function () { return get('/api/vision'); },
    graph: function () { return get('/api/graph'); },

    sessions: function () { return get('/api/sessions'); },
    newSession: function () { return post('/api/session/new', {}); },
    clearSession: function (sessionId) {
      return post('/api/session/clear', { session_id: sessionId });
    },
    renameSession: function (sessionId, name) {
      return post('/api/session/rename', { session_id: sessionId, name: name });
    },
    pinSession: function (sessionId, pinned) {
      return post('/api/session/pin', { session_id: sessionId, pinned: !!pinned });
    },
    tagSession: function (sessionId, add, remove) {
      return post('/api/session/tags', {
        session_id: sessionId,
        add: add || [],
        remove: remove || []
      });
    },

    tags: function () { return get('/api/tags'); },
    createTag: function (name, color) {
      return post('/api/tags/create', { name: name, color: color });
    },
    updateTag: function (id, name, color) {
      var body = { id: id };
      if (name != null) body.name = name;
      if (color != null) body.color = color;
      return post('/api/tags/update', body);
    },
    deleteTag: function (id) { return post('/api/tags/delete', { id: id }); },

    approvals: function () { return get('/api/approvals'); },
    requestWrite: function (path, content, overwrite, sessionId) {
      return post('/api/approvals/request', {
        path: path,
        content: content,
        overwrite: !!overwrite,
        session_id: sessionId || null
      });
    },
    resolveApproval: function (requestId, choice, sessionId) {
      return post('/api/approvals/resolve', {
        request_id: requestId,
        choice: choice,
        session_id: sessionId || null
      });
    },
    audit: function (limit) { return get('/api/audit?limit=' + (limit || 100)); },
    checkCommand: function (command) {
      return post('/api/command/check', { command: command });
    },

    tree: function (path) {
      return get('/api/workspace/tree?path=' + encodeURIComponent(path || '.'));
    },
    file: function (path) {
      return get('/api/workspace/file?path=' + encodeURIComponent(path));
    },
    search: function (path, query, limit) {
      return post('/api/workspace/search', {
        path: path || '.',
        query: query,
        limit: limit || null
      });
    },

    chat: function (message, sessionId, options) {
      return request('POST', '/v1/chat', {
        message: message,
        session_id: sessionId || null
      }, options);
    }
  };

  /* ------------------------------------------------------------------ *
   * shared state
   * ------------------------------------------------------------------ */

  var state = {
    sessionId: null,
    sessions: [],
    tags: [],
    overview: null,
    /** Set by the chat lane so every panel agrees on what is happening. */
    busy: false,
    /** Last turn's counters, for the overview strip. */
    lastTurn: null
  };

  var listeners = [];

  function subscribe(fn) {
    listeners.push(fn);
    return function unsubscribe() {
      var index = listeners.indexOf(fn);
      if (index >= 0) listeners.splice(index, 1);
    };
  }

  function emit(reason) {
    for (var i = 0; i < listeners.length; i++) {
      try { listeners[i](state, reason); } catch (e) {
        /* A broken subscriber must not stop the others. */
        console.error('[zion] subscriber failed', e);
      }
    }
  }

  function setSession(id) {
    if (state.sessionId === id) return;
    state.sessionId = id;
    emit('session');
  }

  function setBusy(busy) {
    if (state.busy === !!busy) return;
    state.busy = !!busy;
    emit('busy');
  }

  function setLastTurn(turn) {
    state.lastTurn = turn;
    emit('turn');
  }

  /* Refresh the shared session + tag lists. Returns the result so a caller can
     render the failure instead of silently keeping stale data. */
  function refreshSessions() {
    return api.sessions().then(function (result) {
      if (!result.ok) return result;
      state.sessions = Array.isArray(result.value.sessions) ? result.value.sessions : [];
      state.tags = Array.isArray(result.value.tags) ? result.value.tags : [];
      emit('sessions');
      return result;
    });
  }

  function refreshTags() {
    return api.tags().then(function (result) {
      if (!result.ok) return result;
      state.tags = Array.isArray(result.value.tags) ? result.value.tags : [];
      emit('tags');
      return result;
    });
  }

  function sessionById(id) {
    for (var i = 0; i < state.sessions.length; i++) {
      if (state.sessions[i].id === id) return state.sessions[i];
    }
    return null;
  }

  window.ZionApi = {
    ok: ok,
    fail: fail,
    get: get,
    post: post,
    api: api,
    state: state,
    subscribe: subscribe,
    setSession: setSession,
    setBusy: setBusy,
    setLastTurn: setLastTurn,
    refreshSessions: refreshSessions,
    refreshTags: refreshTags,
    sessionById: sessionById
  };
})();
