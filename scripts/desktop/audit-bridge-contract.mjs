#!/usr/bin/env node
// Static contract audit for the Hermex desktop bridge (upstream Hermes v1.0.8 renderer).
// Fails if any high-risk bridge contract regresses. Reports upstream bridge-root coverage info.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const bridgePath = path.join(root, 'desktop', 'bridge', 'desktop-bridge.js');
const bridge = fs.readFileSync(bridgePath, 'utf8');
const failures = [];

function requireMatch(name, pattern) {
  const ok = typeof pattern === 'string' ? bridge.includes(pattern) : pattern.test(bridge);
  if (!ok) failures.push(`${name}: missing/incorrect bridge contract`);
}

// Explicit critical namespaces/shapes learned from Windows v13-v20 reports.
requireMatch('zoom.get returns level/percent object', /zoom:\s*\{[\s\S]*?get:\s*async\s*\(\)\s*=>\s*\(\{\s*level:\s*0,\s*percent:\s*100\s*\}\)/);
requireMatch('zoom.onChanged returns unsubscribe function', /onChanged:\s*\(\)\s*=>\s*\(\)\s*=>\s*undefined/);
requireMatch('screenshot explicitly undefined (darwin-only upstream)', /screenshot:\s*undefined/);
requireMatch('gatewayService explicitly undefined', /gatewayService:\s*undefined/);
requireMatch('setNativeTheme sync void', /setNativeTheme:\s*\(\)\s*=>\s*undefined/);
requireMatch('setTitleBarTheme sync void', /setTitleBarTheme:\s*\(\)\s*=>\s*undefined/);
requireMatch('getAgentRoster returns DesktopAgentRoster', /getAgentRoster:\s*(?:async\s*)?\(\)\s*=>\s*\{[\s\S]*?primaryConnectionId:[\s\S]*?sources[\s\S]*?agents:/);
requireMatch('local connection config save/apply implemented', /saveConnectionConfig:\s*async\s*payload\s*=>\s*saveLocalConnectionConfig\(payload\)[\s\S]*?applyConnectionConfig:\s*async\s*payload\s*=>\s*saveLocalConnectionConfig\(payload\)/);
if (bridge.includes("unsupported('Connection reconfiguration')")) {
  failures.push("save/applyConnectionConfig still throws unsupported('Connection reconfiguration')");
}
requireMatch('custom endpoints normalize models/model_details arrays', /normalizeCustomEndpoint[\s\S]*?models:\s*Array\.isArray\(endpoint\.models\)\s*\?\s*endpoint\.models\s*:\s*\[\][\s\S]*?model_details:\s*Array\.isArray\(endpoint\.model_details\)\s*\?\s*endpoint\.model_details\s*:\s*\[\]/);
requireMatch('custom endpoint validate structured fallback', /custom-endpoints\/validate[\s\S]*?models:\s*\[\],\s*model_details:\s*\[\]/);
requireMatch('sessions normalize string id/title', /normalizeSessionRows[\s\S]*?typeof session\.id === 'string'/);
requireMatch('profile sessions sidebar fallback shape', /\/api\/profiles\/sessions\/sidebar[\s\S]*?recents:\s*\{\s*sessions:\s*\[\]/);
requireMatch('windowControls custom enabled', /windowControls:\s*\{\s*custom:\s*true/);
requireMatch('explicit event stub returns unsubscribe function', /const eventStub = \(\) => \(\) => undefined/);

if (/desktop preview|not available in this build|unsupported\(/.test(bridge)) {
  failures.push('preview wording / unsupported placeholder found in desktop-bridge.js');
}
requireMatch('api proxy maps hermes:api via Tauri bridge', /call\(channel, payload\)[\s\S]*?invoke\('hermes_bridge'/);

// Optional upstream root scan: informational unless upstream path available.
const upstreamDefault = path.resolve(root, '../../hermes-agent-rust/hermes-agent-upstream-v1.0.8/apps/desktop/src');
const upstream = process.env.HERMES_UPSTREAM_SRC || upstreamDefault;
let roots = new Set();
if (fs.existsSync(upstream)) {
  const walk = dir => {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) walk(full);
      else if (/\.(ts|tsx)$/.test(entry.name) && !entry.name.includes('.test.')) {
        const text = fs.readFileSync(full, 'utf8');
        for (const m of text.matchAll(/hermesDesktop\s*\??\.\s*([A-Za-z_$][\w$]*)/g)) roots.add(m[1]);
      }
    }
  };
  walk(upstream);
}
const criticalRoots = [
  'api',   'getConnection', 'getConnectionFor', 'getGatewayWsUrl', 'getGatewayWsUrlFor',
  'getConnectionConfig', 'saveConnectionConfig', 'applyConnectionConfig', 'zoom', 'quickEntry',
  'screenshot', 'gatewayService', 'getAgentRoster', 'windowControls', 'setNativeTheme',
  'setTitleBarTheme', 'presence', 'uiPreferences', 'onWindowStateChanged', 'notify',
  'remoteOnlyBackend', 'getConnectionTarget', 'onAgentRosterChanged', 'onRemoteLogout',
  'setPreviewSelectAllActive', 'onPreviewSelectAll',
];

requireMatch('v1.1.1 remote-only connection target and roster/logout events', /remoteOnlyBackend:\s*false[\s\S]*?getConnectionTarget:\s*async\s*\(\)\s*=>\s*null[\s\S]*?onAgentRosterChanged:\s*\(\)\s*=>\s*\(\)\s*=>\s*undefined[\s\S]*?onRemoteLogout:\s*\(\)\s*=>\s*\(\)\s*=>\s*undefined/);
requireMatch('v1.1.1 preview select-all menu bridge', /setPreviewSelectAllActive:\s*\(\)\s*=>\s*undefined[\s\S]*?onPreviewSelectAll:\s*\(\)\s*=>\s*\(\)\s*=>\s*undefined/);
for (const name of criticalRoots) {
  const explicit = new RegExp(`(^|\\n)\\s*(?:${name}|'${name}'|"${name}"):`).test(bridge);
  const alias = new RegExp(`(?:function|const|let|var)\\s+${name}\\b`).test(bridge);
  const listed = bridge.includes(`'${name}'`) || bridge.includes(`"${name}"`);
  if (!explicit && !alias && !listed && roots.size > 0 && roots.has(name)) {
    failures.push(`critical bridge root '${name}' is used upstream but not explicitly mapped`);
  }
}

if (failures.length) {
  console.error(`bridge contract audit FAILED (${failures.length}):`);
  for (const failure of failures) console.error(`  - ${failure}`);
  process.exit(1);
}
console.log(`bridge contract audit OK (${criticalRoots.length} critical contracts; upstream roots scanned: ${roots.size})`);
