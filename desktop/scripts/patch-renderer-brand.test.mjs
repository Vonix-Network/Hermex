import assert from 'node:assert/strict'
import { mkdtempSync, rmSync, writeFileSync, readFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

import { patchRendererBrand } from './patch-renderer-brand.mjs'

const dir = mkdtempSync(join(tmpdir(), 'hermex-brand-patch-'))
try {
  writeFileSync(join(dir, 'index.html'), '<title>Hermes</title><p>Message Hermes</p>')
  writeFileSync(
    join(dir, 'app.js'),
    'const a="Hermes Agent"; const b="Talk to Hermes"; const c="Your Nous account"; const d="Run `hermes update` and `hermes debug` and hermes -p work"; const e="window.hermesDesktop"; const f="/api/hermes/update"; const g="HermesGateway";'
  )
  const result = patchRendererBrand(dir)
  assert.ok(result.replacements >= 4, `expected replacements: ${JSON.stringify(result)}`)
  const app = readFileSync(join(dir, 'app.js'), 'utf8')
  assert.match(app, /"Hermex Agent"/)
  assert.match(app, /"Talk to Hermex"/)
  assert.match(app, /"Your Hermex account"/)
  assert.match(app, /Run `hermex update` and `hermex debug` and hermex -p work/)
  assert.match(app, /window\.hermesDesktop/)
  assert.match(app, /\/api\/hermes\/update/)
  assert.match(app, /HermesGateway/)
  assert.equal(readFileSync(join(dir, 'index.html'), 'utf8'), '<title>Hermex</title><p>Message Hermex</p>')
  console.log('renderer brand patch test OK')
} finally {
  rmSync(dir, { recursive: true, force: true })
}
