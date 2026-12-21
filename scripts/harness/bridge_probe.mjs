import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';

const values = new Map();
const storage = {
  getItem: key => values.get(key) ?? null,
  setItem: (key, value) => values.set(key, value),
  removeItem: key => values.delete(key)
};
let reply;
const window = {
  addEventListener() {},
  __TAURI_INTERNALS__: { invoke: async () => reply }
};
vm.runInNewContext(fs.readFileSync(new URL('../../desktop/bridge/desktop-bridge.js', import.meta.url), 'utf8'), {
  window, localStorage: storage, location: { href: 'http://localhost' },
  document: { addEventListener() {}, documentElement: { dataset: {} } },
  console: { error() {} },
  setInterval, clearInterval, setTimeout, clearTimeout, Uint8Array, Blob, URL, TextEncoder, TextDecoder, atob, btoa
});
const bridge = window.hermesDesktop;
let count = 0;
async function check(name, test) {
  try {
    await test();
    count++;
  } catch (error) {
    throw new Error(name, { cause: error });
  }
}
const plain = value => JSON.parse(JSON.stringify(value));
await check('screenshot absent on Windows', () => assert.equal(bridge.screenshot, undefined));
for (const name of ['gatewayService', 'connections', 'terminal', 'stageFileForAttach']) {
  await check(`${name} is explicit bridge member`, () => assert.ok(['object', 'function'].includes(typeof bridge[name])));
}
for (const name of ['then', 'unknownFeature']) {
  await check(name, () => assert.equal(bridge[name], undefined));
}
await check('connections registry list/save', async () => {
  const registry = await bridge.connections.list();
  assert.ok(Array.isArray(registry.connections));
  const saved = await bridge.connections.save({ id: 'work', name: 'Work', kind: 'local' });
  assert.equal(saved.ok, true);
  assert.equal(saved.registry.primary, 'work');
});
await check('preparedSubmissions journal roundtrip', async () => {
  const initial = JSON.parse(await bridge.preparedSubmissions.read());
  assert.equal(typeof initial, 'object');
  assert.equal(Array.isArray(initial), false);
  await bridge.preparedSubmissions.update('k1', JSON.stringify({ id: '1' }));
  const after = await bridge.preparedSubmissions.compareAndSet('k1', JSON.stringify({ id: '1' }), null);
  assert.equal(after.applied, true);
  assert.equal(after.current, null);
  const cleared = JSON.parse(await bridge.preparedSubmissions.read());
  assert.equal('k1' in cleared, false);
});
await check('gatewayService exposes typed methods', async () => {
  const state = await bridge.gatewayService.get();
  assert.equal(typeof state.enabled, 'boolean');
  assert.equal(typeof bridge.gatewayService.onChanged(() => {}), 'function');
});
for (const name of ['setNativeTheme', 'setTitleBarTheme']) {
  await check(name, () => assert.equal(bridge[name](), undefined));
}
await check('zoom setter is synchronous', () => assert.equal(bridge.zoom.setPercent(100), undefined));
for (const owner of [bridge, bridge.zoom, bridge.presence, bridge.profile, bridge.updates, bridge.quickEntry, bridge.uiPreferences, bridge.windowRelay]) {
  for (const name of Object.keys(owner).filter(key => /^on[A-Z]/.test(key))) {
    await check(name, () => {
      const unsubscribe = owner[name](() => {});
      assert.equal(typeof unsubscribe, 'function');
      unsubscribe();
      unsubscribe();
    });
  }
}
await check('project directory round trip', async () => {
  assert.equal((await bridge.settings.getDefaultProjectDir()).dir, null);
  await bridge.settings.setDefaultProjectDir(' /workspace ');
  assert.equal((await bridge.settings.getDefaultProjectDir()).dir, '/workspace');
  await bridge.settings.setDefaultProjectDir(null);
  assert.equal((await bridge.settings.getDefaultProjectDir()).dir, null);
});
await check('crash notices', async () => assert.deepEqual(plain(await bridge.takeCrashRecoveryNotices()), []));
await check('secret storage capability', async () => assert.equal((await bridge.getSecretStorageEncryption()).on, false));
await check('local/ssh connection apply with target flavor', async () => {
  await bridge.applyConnectionConfig({ mode: 'ssh', sshHost: 'vibegonex@192.168.0.78', sshRemoteFlavor: 'hermex', sshRemoteHermesPath: '~/.hermex' });
  const ssh = await bridge.getConnectionConfig();
  assert.equal(ssh.mode, 'ssh');
  assert.equal(ssh.sshHost, 'vibegonex@192.168.0.78');
  assert.equal(ssh.sshRemoteFlavor, 'hermex');
  assert.equal(ssh.sshRemoteHermesPath, '~/.hermex');
  await bridge.applyConnectionConfig({ mode: 'local', profile: 'work' });
  assert.equal((await bridge.getConnectionConfig()).profile, 'work');
  assert.equal((await bridge.getConnectionConfig()).mode, 'local');
});
reply = { hermesIpc: 'not-found', message: 'backend returned 404' };
for (const [request, expected] of [
  [{ path: '/api/skills?profile=default' }, []],
  [{ path: '/api/skills/hub/official' }, { skills: [] }],
  [{ path: '/api/skills/hub/updates' }, { updates: [] }],
  [{ path: '/api/tools/toolsets' }, []],
  [{ path: '/api/profiles/sessions/pull-requests', method: 'POST' }, { pull_requests: {}, scanned: [] }],
  [{ path: '/api/sessions/search?q=hello' }, { results: [] }]
]) {
  await check(request.path, async () => assert.deepEqual(plain(await bridge.api(request)), expected));
}
await check('missing sessions reject', () => assert.rejects(bridge.api({ path: '/api/sessions/missing' }), /404/));
await check('missing mutations reject', () => assert.rejects(bridge.api({ path: '/api/skills', method: 'PUT' }), /404/));
reply = { hermesIpc: 'error', message: 'backend returned 400' };
await check('backend errors reject', () => assert.rejects(bridge.api({ path: '/api/skills' }), /400/));
reply = { hermesIpc: 'ok', value: { skills: [{ name: 'sample' }] } };
await check('legacy skills array is normalized', async () => {
  assert.deepEqual(plain(await bridge.api({ path: '/api/skills' })), [{ name: 'sample' }]);
});
await check('official hub skills retain their envelope', async () => {
  assert.deepEqual(plain(await bridge.api({ path: '/api/skills/hub/official' })), { skills: [{ name: 'sample' }] });
});
console.log(`${count} bridge assertions`);
