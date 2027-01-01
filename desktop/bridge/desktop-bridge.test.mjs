import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import vm from 'node:vm'

const here = dirname(fileURLToPath(import.meta.url))
const source = readFileSync(join(here, 'desktop-bridge.js'), 'utf8')

function loadBridge(invokeImpl) {
  const storage = new Map()
  const calls = []
  const requests = []
  const localStorage = {
    getItem: key => (storage.has(key) ? storage.get(key) : null),
    setItem: (key, value) => storage.set(key, String(value)),
    removeItem: key => storage.delete(key)
  }
  const document = {
    readyState: 'complete',
    documentElement: { dataset: {} },
    body: {},
    addEventListener: () => {},
    getElementById: () => null,
    querySelectorAll: () => [],
    createElement: () => ({ style: {}, textContent: '', setAttribute: () => {} })
  }
  const sandbox = {
    console,
    setTimeout,
    clearTimeout,
    setInterval: () => ({ unref: () => {} }),
    clearInterval: () => {},
    Promise,
    URL,
    URLSearchParams,
    AbortController,
    TextEncoder,
    TextDecoder,
    localStorage,
    document,
    location: { href: 'http://tauri.localhost/' },
    navigator: {},
    Element: class Element {},
    getComputedStyle: () => ({ getPropertyValue: () => '' }),
    addEventListener: () => {},
    __TAURI_INTERNALS__: { invoke: invokeImpl },
    __TAURI__: {}
  }
  sandbox.window = sandbox
  const wrapped = async (...args) => {
    calls.push(args[1] && args[1].channel)
    requests.push(args[1])
    return invokeImpl(...args)
  }
  sandbox.__TAURI_INTERNALS__.invoke = wrapped
  vm.runInNewContext(source, sandbox, { filename: 'desktop-bridge.js' })
  return { desktop: sandbox.hermesDesktop, storage, sandbox, calls, requests }
}

const { desktop, calls, requests, sandbox } = loadBridge(async (cmd, args) => {
  assert.equal(cmd, 'hermes_bridge')
  const { channel, payload } = args
  switch (channel) {
    case 'hermes:app:version':
      return {
        version: '1.1.2-p1-rs',
        appVersion: '1.1.2-p1-rs',
        clientVersion: '1.1.2-p1-rs',
        backendVersion: '1.1.2-p1-rs',
        branding: 'Hermex by Zeryn Agents',
        platform: 'windows',
        channel: 'stable',
        source: 'local',
        singleBinary: true,
        runningVersion: '1.1.2-p1-rs',
        installedVersion: '1.1.2-p1-rs',
        bundleSwapPending: false,
        bundleOutOfSync: false
      }
    case 'hermes:api':
      if (payload.path === '/api/profiles') {
        return {
          hermesIpc: 'ok',
          value: { profiles: [{ name: 'default', display_name: 'Hermex' }, { name: 'work' }] }
        }
      }
      return { hermesIpc: 'ok', value: {} }
    case 'hermes:updates:check':
      return {
        supported: true,
        ok: true,
        updateAvailable: true,
        currentVersion: '1.1.2-p1-rs',
        latestTag: 'v1.1.2-p2-rs'
      }
    case 'hermes:updates:apply':
      return {
        ok: true,
        updateAvailable: true,
        backendUpdated: true,
        guiUpdated: true,
        manualRestart: true,
        message: 'Hermex updated; restart Hermex to load the new client and backend together.'
      }
    case 'hermes:events:drain':
      return []
    case 'hermes:connection':
    case 'hermes:connection:for':
      return { mode: 'local', connectionId: 'local', profile: (payload && payload.profile) || 'default', sharedPrimary: true }
    case 'hermes:profile:get':
      return { profile: 'work' }
    case 'hermes:profile:remember':
    case 'hermes:profile:set':
      return { profile: payload }
    case 'hermes:app:relaunch':
      return { ok: true }
    case 'hermes:updates:status':
      return { ok: true, bundleSwapPending: false, bundleOutOfSync: false }
    case 'hermes:health:heartbeat':
      return { ok: true, seq: 1 }
    case 'hermes:ssh:probe':
      return {
        ok: true,
        reachable: true,
        flavor: payload.sshRemoteFlavor || 'auto',
        message: 'hermex target found',
        version: 'Hermex v1.1.2-rs (2026.9.24)',
        home: '/home/u/.hermex'
      }
    case 'hermes:remote:connection': {
      const connection = payload.connection || {}
      const configured = connection.remoteFlavor || connection.sshRemoteFlavor || 'auto'
      if (configured === 'hermes') {
        return {
          ok: true,
          connectionId: payload.connectionId,
          protocol: 'hermes',
          backendVersion: '0.22.0',
          baseUrl: 'http://127.0.0.1:1',
          token: 't',
          localWebPort: 1,
          localGatewayPort: 1,
          profile: 'default',
          remoteKind: 'ssh'
        }
      }
      return {
        ok: true,
        connectionId: payload.connectionId,
        protocol: 'hermex',
        // An older Hermex remote has no version in its readiness document;
        // the bridge falls back to /api/status for those.
        backendVersion: configured === 'auto' ? '' : '1.1.2-rs',
        baseUrl: 'http://127.0.0.1:1',
        token: 't',
        localWebPort: 1,
        localGatewayPort: 2,
        profile: 'default',
        remoteKind: 'ssh'
      }
    }
    case 'hermes:remote:update-managed': {
      const connection = payload.connection || {}
      const id = payload.connectionId || connection.id
      const correlationId = payload.correlationId || 'corr-test'
      return {
        connectionId: id,
        correlationId,
        ok: true,
        updateOk: true,
        restoreOk: true,
        outcome: 'updated',
        exitCode: 0,
        receipt: {
          correlationId,
          outcome: 'success',
          preVersion: '1.1.2-rs',
          postVersion: '1.1.2-p1-rs',
          userAction: null
        },
        scopes: [{ profile: payload.profile || 'default', restored: true }],
        message: 'Remote Hermex updated from v1.1.2-rs to v1.1.2-p1-rs.'
      }
    }
    case 'hermes:remote:api':
      if (payload.path === '/api/hermes/update/check') {
        throw new Error('official Hermes remote update check must never reach the remote backend')
      }
      if (payload.path === '/api/status') {
        return { hermesIpc: 'ok', value: { status: 'ok', version: '1.1.2-p2-rs' } }
      }
      if (payload.path === '/api/model/options?explicit_only=1') {
        return {
          hermesIpc: 'ok',
          value: {
            model: 'z-ai/glm-5.3',
            provider: 'nous',
            providers: [{ slug: 'nous', name: 'Nous Portal', models: ['z-ai/glm-5.3'], total_models: 1 }]
          }
        }
      }
      return { hermesIpc: 'ok', value: {} }
    case 'hermes:log-error':
      return null
    case 'hermes:diagnostics:export':
      return { ok: true, path: '/tmp/hermex-diagnostics.zip', requested: payload || null }
    default:
      return null
  }
})

assert.ok(desktop, 'bridge should expose window.hermesDesktop')
assert.ok(calls.includes('hermes:health:heartbeat'), 'bridge should send an initial renderer heartbeat')
assert.equal(typeof desktop.userDevice, 'object', 'userDevice must be a bridge object (not a function)')
assert.equal(typeof desktop.userDevice.state, 'function', 'userDevice.state must be a function')
const deviceState = await desktop.userDevice.state()
assert.equal(typeof deviceState.descriptor.os, 'string')
assert.equal(typeof deviceState.agents, 'object')

// Unified build: client, backend, and version API all report the same tag.
const version = await desktop.getVersion()
assert.equal(version.version, '1.1.2-p1-rs')
assert.equal(version.appVersion, '1.1.2-p1-rs')
assert.equal(version.clientVersion, '1.1.2-p1-rs')
assert.equal(version.backendVersion, '1.1.2-p1-rs')

const roster = await desktop.getAgentRoster()
assert.equal(roster.primaryConnectionId, 'local')
assert.equal(roster.sources[0].connectionId, 'local')
assert.equal(JSON.stringify(roster.agents.map(agent => agent.profile)), JSON.stringify(['default', 'work']))
assert.equal(roster.agents[0].connectionId, 'local')
assert.equal(roster.agents[0].handle, 'default')
assert.equal(roster.agents[0].profileMetadata.display_name, 'Hermex')

const journal = await desktop.preparedSubmissions.read()
assert.equal(typeof journal, 'string')
assert.deepEqual(JSON.parse(journal), {})

const updateCheck = await desktop.updates.check()
assert.equal(updateCheck.updateAvailable, true)
assert.equal(updateCheck.currentVersion, '1.1.2-p1-rs')
assert.equal(updateCheck.latestTag, 'v1.1.2-p2-rs')

const applied = await desktop.updates.apply()
assert.equal(applied.ok, true)
assert.equal(applied.updateAvailable, true)
assert.match(applied.message, /restart Hermex/i)
assert.ok(calls.includes('hermes:updates:apply'), 'updates.apply must route through the Tauri updater channel')

// The update screen's progress comes from the updater's own milestones, streamed over the
// bridge: the real stage, the real message and the real percent, and nothing invented.
const progressEvents = []
const stopProgress = desktop.updates.onProgress(payload => progressEvents.push(payload))
desktop.__hermex.dispatchBackendEvent({
  channel: 'update-progress',
  payload: { stage: 'prepare', message: 'Querying release metadata (3 attempts)...', percent: null, at: 1 }
})
desktop.__hermex.dispatchBackendEvent({
  channel: 'update-progress',
  payload: { stage: 'fetch', message: 'archive downloaded, SHA-256 matched', percent: 60, at: 2 }
})
desktop.__hermex.dispatchBackendEvent({
  channel: 'update-progress',
  payload: { stage: 'error', message: 'staged binary failed `--version`; nothing was swapped', percent: null, at: 3 }
})
// A payload without a stage is not progress and must not reach the screen.
desktop.__hermex.dispatchBackendEvent({ channel: 'update-progress', payload: { message: 'noise' } })
// Another channel must not reach the progress listener either.
desktop.__hermex.dispatchBackendEvent({ channel: 'update-status', payload: { stage: 'done', percent: 100 } })
stopProgress()

assert.equal(progressEvents.length, 3)
assert.equal(progressEvents[0].stage, 'prepare')
assert.equal(progressEvents[0].message, 'Querying release metadata (3 attempts)...')
assert.equal(progressEvents[0].percent, null)
assert.equal(progressEvents[1].stage, 'fetch')
assert.equal(progressEvents[1].percent, 60)
assert.equal(progressEvents[2].stage, 'error')
assert.equal(progressEvents[2].message, 'staged binary failed `--version`; nothing was swapped')
assert.equal(progressEvents[2].percent, null)
assert.equal(progressEvents[2].error, null)

// A remote-scoped API call must never be answered with local profiles (local agents under remote).
const remoteProfiles = await desktop.api({ path: '/api/profiles', method: 'GET', connectionId: 'conn-2' })
assert.equal(remoteProfiles.profiles.length, 0)
const localProfiles = await desktop.api({ path: '/api/profiles', method: 'GET' })
assert.equal(localProfiles.profiles.length, 2)

const sshSaved = await desktop.connections.save({ kind: 'ssh', label: 'Remote box', host: 'user@box:2222', remoteFlavor: 'hermex' })
const sshTest = await desktop.connections.test(sshSaved.connection.id)
assert.equal(sshTest.ok, true)
assert.equal(sshTest.flavor, 'hermex')
assert.ok(calls.includes('hermes:ssh:probe'), 'SSH connection test should probe through hermes:ssh:probe')
const sshId = sshSaved.connection.id

// Remote Hermex older backend (1.1.2-rs) vs local client (1.1.2-p1-rs): machine check reports
// the real remote version and marks the remote behind, without ever calling official Hermes check.
const remoteUpdate = await desktop.api({ path: '/api/hermes/update/check', method: 'GET', connectionId: sshId, profile: 'default' })
assert.equal(remoteUpdate.update_available, true)
assert.equal(remoteUpdate.current_version, '1.1.2-rs')
assert.equal(remoteUpdate.can_apply, true)
assert.equal(remoteUpdate.source_version, '1.1.2-p1-rs')
assert.equal(remoteUpdate.behind, 1)

// getVersion scoped to the remote returns the local app version beside the remote backend version.
const remoteVersion = await desktop.getVersion({ connectionId: sshId, profile: 'default' })
assert.equal(remoteVersion.appVersion, '1.1.2-p1-rs')
assert.equal(remoteVersion.clientVersion, '1.1.2-p1-rs')
assert.equal(remoteVersion.backendVersion, '1.1.2-rs')

// An older Hermex serve (no version in readiness) falls back to the remote /api/status version.
const autoSaved = await desktop.connections.save({ kind: 'ssh', label: 'Old Hermex', host: 'user@old', remoteFlavor: 'auto' })
const autoVersion = await desktop.getVersion({ connectionId: autoSaved.connection.id })
assert.equal(autoVersion.backendVersion, '1.1.2-p2-rs')

// Upstream Hermes remotes are refused honestly (no official Hermes update checks or updates).
const upstreamSaved = await desktop.connections.save({ kind: 'ssh', label: 'Hermes box', host: 'user@hermes', remoteFlavor: 'hermes' })
const upstreamCheck = await desktop.api({ path: '/api/hermes/update/check', method: 'GET', connectionId: upstreamSaved.connection.id, profile: 'default' })
assert.equal(upstreamCheck.update_available, false)
assert.equal(upstreamCheck.can_apply, false)
assert.match(upstreamCheck.message, /cannot update/i)
const upstreamManaged = await desktop.connections.updateManaged(upstreamSaved.connection.id)
assert.equal(upstreamManaged.outcome, 'refused')
assert.equal(upstreamManaged.ok, false)
assert.match(upstreamManaged.message, /cannot update an upstream Hermes/i)

// Managed SSH update shape + fan-out used by the renderer's Update all.
const managed = await desktop.connections.updateManaged(sshId)
assert.equal(managed.ok, true)
assert.equal(managed.updateOk, true)
assert.equal(managed.restoreOk, true)
assert.equal(managed.outcome, 'updated')
assert.equal(managed.exitCode, 0)
assert.equal(managed.receipt.outcome, 'success')
assert.equal(managed.receipt.preVersion, '1.1.2-rs')
assert.equal(managed.receipt.postVersion, '1.1.2-p1-rs')
assert.equal(managed.scopes[0].restored, true)

const localManaged = await desktop.connections.updateManaged('local')
assert.equal(localManaged.outcome, 'refused')
assert.equal(localManaged.ok, false)
assert.match(localManaged.message, /embedded Hermex updater/i)

const targetKey = row => JSON.stringify([
  row.kind ?? null,
  row.url ?? null,
  row.authMode ?? null,
  row.org ?? null,
  row.host ?? null,
  row.user ?? null,
  row.port ?? null,
  row.keyPath ?? null,
  row.remoteHermesPath ?? null,
  row.remoteProfile ?? null
])
const all = await desktop.connections.updateAll({
  onlyTargets: [
    { id: sshId, target: targetKey(sshSaved.connection) },
    { id: 'local', target: targetKey({ kind: 'local' }) }
  ]
})
assert.equal(all.ok, true)
const sshRow = all.results.find(row => row.connectionId === sshId)
assert.equal(sshRow.ok, true)
assert.match(sshRow.detail, /Remote Hermex updated/i)
const localRow = all.results.find(row => row.connectionId === 'local')
assert.equal(localRow.ok, true)
assert.equal(localRow.kind, 'local')
assert.ok(calls.includes('hermes:updates:apply'), 'Update all local row must route through the app updater')

// A confirmed target that moved is skipped, never updated.
const stale = await desktop.connections.updateAll({
  onlyTargets: [{ id: sshId, target: 'stale-target' }]
})
assert.equal(stale.results.length, 1)
assert.equal(stale.results[0].skipped, true)
assert.equal(stale.results[0].reason, 'target-changed')
assert.equal(stale.results[0].ok, false)

// Local Nous is removed, but a remote Hermes instance keeps its own Nous Portal models/auth over the tunnel.
const remoteOptions = await desktop.api({ path: '/api/model/options?explicit_only=1', method: 'GET', connectionId: sshId, profile: 'default' })
assert.equal(remoteOptions.provider, 'nous')
assert.equal(remoteOptions.model, 'z-ai/glm-5.3')
assert.equal(remoteOptions.providers[0].slug, 'nous')

const saved = await desktop.connections.save({ name: 'Probe', kind: 'ssh', host: 'example' })
assert.equal(saved.ok, true)
assert.ok(saved.registry && Array.isArray(saved.registry.connections), 'connections.save returns registry')

// Local profile-scoped REST requests forward the ambient profile to the backend, matching
// upstream pathWithProfileScope (explicit ?profile= wins; profile-named paths stay untouched).
const lastApiPath = () => {
  const api = [...requests].reverse().find(request => request && request.channel === 'hermes:api')
  return api && api.payload && api.payload.path
}
await desktop.api({ path: '/api/sessions', method: 'GET', profile: 'work' })
assert.equal(lastApiPath(), '/api/sessions?profile=work')
await desktop.api({ path: '/api/sessions/search?q=hi&profile=other', method: 'GET', profile: 'work' })
assert.equal(lastApiPath(), '/api/sessions/search?q=hi&profile=other')
await desktop.api({ path: '/api/profiles/work', method: 'GET', profile: 'default' })
assert.equal(lastApiPath(), '/api/profiles/work')
await desktop.api({ path: '/api/profiles/sessions/sidebar?recents_profile=all', method: 'GET', profile: 'work' })
assert.equal(lastApiPath(), '/api/profiles/sessions/sidebar?recents_profile=all&profile=work')
await desktop.api({ path: '/api/profiles/sessions', method: 'GET', profile: 'work' })
assert.equal(lastApiPath(), '/api/profiles/sessions?profile=work')
await desktop.api({ path: '/api/config', method: 'GET' })
assert.equal(lastApiPath(), '/api/config')

// Local descriptors carry the requested profile + sharedPrimary so the renderer routes
// secondary-profile calls over the single local primary socket instead of a second dial.
const shared = await desktop.getConnection('work')
assert.equal(shared.profile, 'work')
assert.equal(shared.sharedPrimary, true)
assert.equal(shared.connectionId, 'local')
const profileConn = await desktop.getConnectionFor({ connectionId: 'local', profile: 'murphy' })
assert.equal(profileConn.profile, 'murphy')
const activeProfile = await desktop.profile.get()
assert.equal(activeProfile.profile, 'work')
assert.equal((await desktop.profile.remember('murphy')).profile, 'murphy')
assert.equal((await desktop.profile.set('default')).profile, 'default')

// Version/relaunch bridge wiring (Bug B): skew flags pass through and relaunch calls Tauri.
assert.equal(version.bundleSwapPending, false)
assert.equal(version.bundleOutOfSync, false)
assert.equal(version.installedVersion, '1.1.2-p1-rs')
await desktop.relaunchApp()
assert.ok(calls.includes('hermes:app:relaunch'), 'relaunchApp must route through hermes:app:relaunch')

// A newer on-disk binary surfaces bundleSwapPending for the renderer's restart notice.
const skewedBridge = loadBridge(async (cmd, args) => {
  if (args && args.channel === 'hermes:app:version') {
    return {
      version: '1.1.2-p2-rs',
      appVersion: '1.1.2-p2-rs',
      clientVersion: '1.1.2-p2-rs',
      backendVersion: '1.1.2-p2-rs',
      runningVersion: '1.1.2-p2-rs',
      installedVersion: '1.1.2-p3-rs',
      bundleSwapPending: true,
      bundleOutOfSync: false,
      versionSkewMessage: 'Restart Hermex to load the update.'
    }
  }
  return null
})
const skewed = await skewedBridge.desktop.getVersion()
assert.equal(skewed.runningVersion, '1.1.2-p2-rs')
assert.equal(skewed.installedVersion, '1.1.2-p3-rs')
assert.equal(skewed.bundleSwapPending, true)
assert.equal(skewed.bundleOutOfSync, false)
assert.match(skewed.versionSkewMessage, /Restart Hermex/)

// Renderer errors and diagnostics export route through the native bridge into the shared log.
await desktop.logLine('renderer diagnostic')
assert.ok(
  requests.some(request => request && request.channel === 'hermes:log-error' && request.payload && request.payload.kind === 'log'),
  'logLine forwards to hermes:log-error'
)
const exported = await desktop.exportDiagnostics({ frontend_version: '1.1.2-p4-rs' })
assert.equal(exported.ok, true)
assert.ok(calls.includes('hermes:diagnostics:export'), 'exportDiagnostics calls native channel')
assert.equal(exported.requested.frontend_version, '1.1.2-p4-rs')

// No invoke (or a failed app:version call) must report an honest unavailable version, never a stale 1.1.1.
const fallbackBridge = loadBridge(async (cmd, args) => {
  if (args && args.channel === 'hermes:app:version') throw new Error('invoke unavailable')
  return null
})
const fallbackVersion = await fallbackBridge.desktop.getVersion()
assert.equal(fallbackVersion.version, '')
assert.equal(fallbackVersion.appVersion, '')
assert.equal(fallbackVersion.clientVersion, '')
assert.equal(fallbackVersion.backendVersion, '')
assert.ok(!JSON.stringify(fallbackVersion).includes('1.1.1'), 'fallback must not claim a hardcoded release')

console.log('desktop bridge tests OK')
