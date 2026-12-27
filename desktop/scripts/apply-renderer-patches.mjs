#!/usr/bin/env node
// Apply Hermex's pinned renderer source overlay to the upstream v1.1.1 checkout before `vite build`.
// These files are the minimal Hermex-only UI changes (no official feeds, Hermex Router coming soon,
// model-pill loading fallback/errors, SSH target toggle buttons). Branding is applied to the built
// dist separately by patch-renderer-brand.mjs.
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const scriptDir = path.dirname(fileURLToPath(import.meta.url))
const overlay = path.resolve(scriptDir, '../renderer-patches')
const root = process.argv[2]
if (!root) {
  console.error('usage: apply-renderer-patches.mjs <upstream-checkout>')
  process.exit(2)
}

function copyDir(source, target) {
  for (const entry of fs.readdirSync(source, { withFileTypes: true })) {
    const from = path.join(source, entry.name)
    const to = path.join(target, entry.name)
    if (entry.isDirectory()) {
      copyDir(from, to)
    } else if (entry.isFile()) {
      fs.mkdirSync(path.dirname(to), { recursive: true })
      fs.copyFileSync(from, to)
    }
  }
}

copyDir(overlay, root)
let count = 0
for (const entry of fs.readdirSync(overlay, { recursive: true, withFileTypes: true })) {
  if (entry.isFile()) count += 1
}
console.log(`applied ${count} Hermex renderer source overlay files to ${root}`)
