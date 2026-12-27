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
    return invokeImpl(...args)
  }
  sandbox.__TAURI_INTERNALS__.invoke = wrapped
  vm.runInNewContext(source, sandbox, { filename: 'desktop-bridge.js' })
  return { desktop: sandbox.hermesDesktop, storage, sandbox, calls }
}

const { desktop, calls } = loadBridge(async (cmd, args) => {
  assert.equal(cmd, 'hermes_bridge')
  const { channel, payload } = args
  switch (channel) {
    case 'hermes:app:version':
      return {
        version: '1.1.0-p2-rs',
        appVersion: '1.1.0-p2-rs',
        clientVersion: '1.1.0-p2-rs',
        backendVersion: '1.1.0-p2-rs',
        branding: 'Hermex by Zeryn Agents',
        platform: 'windows',
        channel: 'stable'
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
      return { supported: true, updateAvailable: false, currentVersion: '1.1.0-p2-rs' }
    case 'hermes:events:drain':
      return []
    case 'hermes:health:heartbeat':
      return { ok: true, seq: 1 }
    case 'hermes:ssh:probe':
      return { ok: true, reachable: true, flavor: payload.sshRemoteFlavor || 'auto', message: 'hermex target found', version: '1.1.0', home: '/home/u/.hermex' }
    case 'hermes:remote:api':
      if (payload.path === '/api/hermes/update/check') {
        throw new Error('official Hermes remote update check must never reach the remote backend')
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

const version = await desktop.getVersion()
assert.equal(version.appVersion, '1.1.0-p2-rs')
assert.equal(version.clientVersion, '1.1.0-p2-rs')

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

const applied = await desktop.updates.apply()
assert.match(applied.command, /^hermex update$/)
assert.match(applied.message, /`hermex update`/)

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

// Local Nous is removed, but a remote Hermes instance keeps its own Nous Portal models/auth over the tunnel.
const remoteOptions = await desktop.api({ path: '/api/model/options?explicit_only=1', method: 'GET', connectionId: sshSaved.connection.id, profile: 'default' })
assert.equal(remoteOptions.provider, 'nous')
assert.equal(remoteOptions.model, 'z-ai/glm-5.3')
assert.equal(remoteOptions.providers[0].slug, 'nous')

// Official Hermes backend update checks are intercepted for remote connections (never forwarded).
const remoteUpdate = await desktop.api({ path: '/api/hermes/update/check', method: 'GET', connectionId: sshSaved.connection.id, profile: 'default' })
assert.equal(remoteUpdate.update_available, false)
assert.match(remoteUpdate.message, /disabled in Hermex/i)

const saved = await desktop.connections.save({ name: 'Probe', kind: 'ssh', host: 'example' })
assert.equal(saved.ok, true)
assert.ok(saved.registry && Array.isArray(saved.registry.connections), 'connections.save returns registry')

console.log('desktop bridge tests OK')
