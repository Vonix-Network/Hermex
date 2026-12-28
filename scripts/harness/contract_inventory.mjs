import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';

const repo = fileURLToPath(new URL('../../', import.meta.url));
// Desktop renderer remains pinned to upstream v1.0.8 per D24/D28; bridge contracts are checked
// against that renderer until the desktop lane re-pins it.
const upstream = process.env.HERMES_UPSTREAM_SRC ||
  path.resolve(repo, '../../hermes-agent-rust/hermes-agent-upstream-v1.0.8/apps/desktop/src');
const read = file => fs.readFileSync(file, 'utf8');
const require = createRequire(import.meta.url);
const ts = [process.env.HERMEX_TYPESCRIPT, 'typescript',
  path.resolve(upstream, '../node_modules/typescript'),
  path.resolve(upstream, '../../../node_modules/typescript'),
  path.join(process.env.HOME || '', '.hermes/profiles/murphy/lsp/node_modules/typescript')]
  .filter(Boolean).map(name => {
    try { return require(name); } catch (error) {
      if (error.code !== 'MODULE_NOT_FOUND') throw error;
    }
  }).find(Boolean);
assert(ts, 'TypeScript is required. Set HERMEX_TYPESCRIPT to its installed module path.');

function* sources(dir) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const file = path.join(dir, entry.name);
    if (entry.isDirectory() && !entry.name.startsWith('__')) yield* sources(file);
    if (entry.isFile() && /\.[cm]?tsx?$/.test(file) && !/\.(?:test|spec|d)\.[cm]?tsx?$/.test(file)) yield file;
  }
}

const refs = { bridge: new Map(), http: new Map(), rpc: new Map() };
function discover(kind, name, file, node) {
  const line = file.getLineAndCharacterOfPosition(node.getStart()).line + 1;
  if (!refs[kind].has(name)) refs[kind].set(name, path.relative(upstream, file.fileName) + ':' + line);
}

function member(node) {
  if (ts.isPropertyAccessExpression(node)) return [node.expression, node.name.text];
  if (ts.isElementAccessExpression(node) && ts.isStringLiteral(node.argumentExpression)) {
    return [node.expression, node.argumentExpression.text];
  }
  return [];
}

for (const source of sources(upstream)) {
  const file = ts.createSourceFile(source, read(source), ts.ScriptTarget.Latest, true);
  const canonical = source.endsWith('/api/canonical-protocol.ts');
  const aliases = new Map();
  function bridgePath(node) {
    if (ts.isIdentifier(node)) return aliases.get(node.text);
    const [owner, key] = member(node);
    if (!owner) return undefined;
    if (key === 'hermesDesktop' && /^(window|globalThis)$/.test(owner.getText())) return '';
    const prefix = bridgePath(owner);
    return prefix === undefined ? undefined : [prefix, key].filter(Boolean).join('.');
  }
  function visit(node) {
    if (ts.isVariableDeclaration(node) && node.initializer && ts.isIdentifier(node.name)) {
      const value = bridgePath(node.initializer);
      if (value !== undefined) aliases.set(node.name.text, value);
    }
    const bridge = bridgePath(node);
    if (bridge) discover('bridge', bridge, file, node);
    if (ts.isStringLiteralLike(node) || ts.isTemplateExpression(node)) {
      const value = ts.isTemplateExpression(node)
        ? node.head.text + node.templateSpans.map(span =>
          (/^(suffix|qs|querySuffix|query|undo)$/.test(span.expression.getText(file)) && !span.literal.text
            ? '' : '{param}') + span.literal.text).join('')
        : node.text;
      if (value.startsWith('/api/')) discover('http', value.split('?')[0], file, node);
      if (/^[a-z][\w]*(?:\.[a-z][\w]*)+$/.test(value) || value === 'ping') {
        const parent = node.parent;
        const call = ts.isCallExpression(parent) ? parent.expression.getText(file) : '';
        if (canonical || /(?:^|\.)(?:request(?:Gateway\w*|For\w*)?|sendRpc|rpc)$/.test(call)) {
          discover('rpc', value, file, node);
        }
      }
    }
    ts.forEachChild(node, visit);
  }
  visit(file);
}

const window = { addEventListener() {} };
vm.runInNewContext(read(path.join(repo, 'desktop/bridge/desktop-bridge.js')), {
  window, document: { addEventListener() {}, documentElement: { dataset: {} } },
  console: { error() {} }
});
const gateway = [path.join(repo, 'src/gateway.rs'),
  ...fs.readdirSync(path.join(repo, 'src/gateway')).filter(name => name.endsWith('.rs'))
    .map(name => path.join(repo, 'src/gateway', name))].map(read).join('\n');
const methods = new Set([...gateway.matchAll(/((?:"[a-z][\w.]*"\s*\|\s*)*"[a-z][\w.]*")\s*=>/g)]
  .flatMap(match => [...match[1].matchAll(/"([^"]+)"/g)].map(item => item[1])));
const webFiles = ['ui_preferences', ...fs.readdirSync(path.join(repo, 'src'))
  .filter(name => /^web_.*\.rs$/.test(name) || name === 'web_server.rs')
  .map(name => name.replace(/\.rs$/, ''))];
const web = [...new Set(webFiles)].map(name => read(path.join(repo, 'src', name + '.rs'))).join('\n');
const paths = new Set([...web.matchAll(/"(\/api\/[\w/.{}-]+)"/g)].map(match => match[1]));
const dynamicPaths = [
  '/api/sessions/{param}',
  '/api/sessions/{param}/messages',
  '/api/providers/custom-endpoints/{param}',
  '/api/providers/custom-endpoints/{param}/activate',
  '/api/providers/custom-endpoints/validate',
  '/api/providers/oauth/{param}/start',
  '/api/providers/oauth/sessions/{param}',
  '/api/skills/hub/{param}',
  '/api/ws'
];
const available = {
  bridge: name => name.split('.').reduce((value, key) => value?.[key], window.hermesDesktop) !== undefined,
  http: name => paths.has(name) || dynamicPaths.includes(name),
  rpc: name => methods.has(name)
};
const platformRefusals = {
  bridge: new Set(['screenshot', 'screenshot.capture', 'screenshot.getSettings', 'screenshot.onRequest', 'screenshot.onStatus', 'screenshot.openPermissionSettings', 'screenshot.setEnabled']),
  http: new Set(),
  rpc: new Set()
};
const missing = Object.fromEntries(Object.entries(refs).map(([kind, values]) => [
  kind, [...values.keys()].filter(name => (kind !== 'http' || /^\/api\/[A-Za-z0-9_./{}-]+$/.test(name)) && !available[kind](name) && !platformRefusals[kind].has(name)).sort()
]));
if (process.argv.includes('--list-gaps')) {
  console.log(JSON.stringify(missing, null, 2));
} else {
  const baseline = JSON.parse(read(new URL('./contract_gaps.json', import.meta.url)));
  for (const [kind, values] of Object.entries(refs)) {
    assert(values.size > 0, `No ${kind} contracts discovered`);
    const newGaps = missing[kind].filter(name => !baseline[kind].includes(name));
    const resolved = baseline[kind].filter(name => !missing[kind].includes(name));
    assert.deepEqual(newGaps.map(name => `${name} (${values.get(name)})`), [], `New ${kind} contract gaps`);
    assert.deepEqual(resolved, [], `Stale ${kind} gap entries`);
    const roots = kind === 'bridge' ? ` across ${new Set([...values.keys()].map(name => name.split('.')[0])).size} roots` : '';
    console.log(`${kind}: ${values.size} contracts${roots}, ${missing[kind].length} known gaps`);
  }
}
