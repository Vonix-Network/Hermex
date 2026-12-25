#!/usr/bin/env node
// Hermex-only renderer brand patch (RB-05). Applied to the built upstream React renderer
// (desktop/tauri/renderer-dist) before it is embedded in the Tauri shell. Upstream code,
// protocol identifiers (window.hermesDesktop, hermes://, /api/hermes/*, HERMES_* env vars) and
// license/attribution files are untouched; user-visible "Hermes" labels become "Hermex" and
// CLI examples say "hermex <command>".
import fs from 'node:fs'
import path from 'node:path'
import { pathToFileURL } from 'node:url'

const SKIP_DIRS = new Set(['licenses', 'node_modules', '.git'])
const TEXT_EXT = new Set(['.js', '.mjs', '.cjs', '.html', '.css', '.json', '.svg', '.txt', '.xml'])

const EXACT = [
  ['Your Nous account', 'Your Hermex account'],
  ['Nous account stays signed in', 'Hermex account stays signed in'],
  ['Nous account is scheduled', 'Hermex account is scheduled'],
  ['Nous account', 'Hermex account']
]

const HERMES_WORD = /\bHermes\b/g
const HERMES_CLI_TAIL = '\\s+(?:-{1,2}[A-Za-z]|[a-z][a-z0-9-]*\\b|\\$\\{)'
const HERMES_CLI = new RegExp(`(?<![A-Za-z0-9_/.-])hermes(?=${HERMES_CLI_TAIL})`, 'g')
const HERMES_CLI_ESCAPED = new RegExp(`(\\\\[nb])hermes(?=${HERMES_CLI_TAIL})`, 'g')

function rewrite(text) {
  let out = text
  for (const [before, after] of EXACT) {
    out = out.split(before).join(after)
  }
  out = out.replace(HERMES_WORD, 'Hermex')
  out = out.replace(HERMES_CLI, 'hermex')
  out = out.replace(HERMES_CLI_ESCAPED, '$1hermex')
  return out
}

function walk(dir, files = []) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.isDirectory()) {
      if (SKIP_DIRS.has(entry.name)) continue
      walk(path.join(dir, entry.name), files)
    } else if (entry.isFile()) {
      files.push(path.join(dir, entry.name))
    }
  }
  return files
}

export function patchRendererBrand(dir) {
  if (!fs.existsSync(dir)) {
    throw new Error(`renderer dist not found: ${dir}`)
  }
  let changedFiles = 0
  let replacements = 0
  const remaining = []
  for (const file of walk(dir)) {
    if (!TEXT_EXT.has(path.extname(file).toLowerCase())) continue
    const before = fs.readFileSync(file, 'utf8')
    const after = rewrite(before)
    if (after !== before) {
      fs.writeFileSync(file, after)
      changedFiles += 1
      replacements += (before.match(/\bHermes\b/g) || []).length
    }
    if (/\bHermes\b/.test(after)) {
      remaining.push(path.relative(dir, file))
    }
    if (file.endsWith('.html') || file.endsWith('.js')) {
      if (/\bHermes\b/.test(after)) remaining.push(path.relative(dir, file))
    }
  }
  const uniqueRemaining = [...new Set(remaining)]
  if (uniqueRemaining.length > 0) {
    throw new Error(`Hermes labels remain in renderer dist: ${uniqueRemaining.slice(0, 10).join(', ')}`)
  }
  return { changedFiles, replacements }
}

const isCli = process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href
if (isCli) {
  const dir = process.argv[2]
  if (!dir) {
    console.error('usage: patch-renderer-brand.mjs <renderer-dist>')
    process.exit(2)
  }
  const result = patchRendererBrand(dir)
  console.log(`renderer brand patch applied: ${result.replacements} Hermes labels in ${result.changedFiles} files (${dir})`)
}
