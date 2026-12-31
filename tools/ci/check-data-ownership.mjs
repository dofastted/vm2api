#!/usr/bin/env node
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')
const SIDES = {
  rust: { dir: 'crates', ext: '.rs' },
}
const WRITE_PATTERNS = [
  /\binsert\s+into\s+(?:only\s+)?(?:\\?")?([a-z_][a-z0-9_]*)/gi,
  /\bupdate\s+(?:only\s+)?(?:\\?")?([a-z_][a-z0-9_]*)(?:\\?")?\s+(?:as\s+[a-z_]\w*\s+)?set\b/gi,
  /\bdelete\s+from\s+(?:only\s+)?(?:\\?")?([a-z_][a-z0-9_]*)/gi,
  /\btruncate\s+(?:table\s+)?(?:only\s+)?(?:\\?")?([a-z_][a-z0-9_]*)/gi,
]
const SIDE_WRITE_PATTERNS = {
  rust: [/\bbuild_unnest_insert_sql\(\s*"([a-z_][a-z0-9_]*)"/g],
}

export function tablesFromMigrations(root = REPO_ROOT) {
  const dir = path.join(root, 'migrations')
  const out = new Set()
  for (const file of fs.readdirSync(dir)) {
    if (!file.endsWith('.sql')) continue
    const sql = fs.readFileSync(path.join(dir, file), 'utf8')
    for (const m of sql.matchAll(/create\s+table\s+(?:if\s+not\s+exists\s+)?(?:\\?")?([a-z_][a-z0-9_]*)/gi))
      out.add(m[1].toLowerCase())
  }
  return out
}

function* walk(dir) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === 'target' || entry.name === 'node_modules') continue
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) yield* walk(full)
    else yield full
  }
}

function isTestFile(side, rel) {
  if (side === 'rust') return /(^|\/)(tests?|tests\.rs)(\/|$)/.test(rel) || rel.endsWith('/tests.rs')
  return false
}

export function productionText(side, text) {
  let body = text
  if (side === 'rust') {
    const cut = body.search(/^#\[cfg\(test\)\]/m)
    if (cut >= 0) body = body.slice(0, cut)
  }
  return body
    .split('\n')
    .filter((line) => !/^\s*(\/\/|\/\*|\*|--)/.test(line))
    .join('\n')
}

export function observedWriters(root = REPO_ROOT, known = tablesFromMigrations(root)) {
  const writers = new Map()
  for (const [side, { dir, ext }] of Object.entries(SIDES)) {
    const base = path.join(root, dir)
    if (!fs.existsSync(base)) continue
    for (const file of walk(base)) {
      if (!file.endsWith(ext)) continue
      const rel = path.relative(base, file).split(path.sep).join('/')
      if (isTestFile(side, rel)) continue
      const text = productionText(side, fs.readFileSync(file, 'utf8'))
      for (const pattern of [...WRITE_PATTERNS, ...(SIDE_WRITE_PATTERNS[side] || [])]) {
        for (const m of text.matchAll(pattern)) {
          const table = m[1].toLowerCase()
          if (!known.has(table)) continue
          if (!writers.has(table)) writers.set(table, new Set())
          writers.get(table).add(side)
        }
      }
    }
  }
  return writers
}

export function compare(declared, observed) {
  const problems = []
  const names = new Set([...Object.keys(declared), ...observed.keys()])
  for (const table of [...names].sort()) {
    const want = declared[table]?.writers ? [...declared[table].writers].sort() : null
    const got = observed.has(table) ? [...observed.get(table)].sort() : []
    if (want === null)
      problems.push(`${table}: written by ${got.join('+')} but not declared in contracts/data-ownership.json`)
    else if (want.join('+') !== got.join('+'))
      problems.push(`${table}: declared writers [${want.join(', ')}], code writes it from [${got.join(', ')}]`)
  }
  return problems
}

function main() {
  const observed = observedWriters()
  if (process.argv.includes('--print')) {
    const tables = {}
    for (const [t, sides] of [...observed].sort(([a], [b]) => a.localeCompare(b)))
      tables[t] = { writers: [...sides].sort() }
    console.log(JSON.stringify({ tables }, null, 1))
    return 0
  }
  const contract = JSON.parse(fs.readFileSync(path.join(REPO_ROOT, 'contracts', 'data-ownership.json'), 'utf8'))
  const problems = compare(contract.tables, observed)
  if (problems.length) {
    for (const p of problems) console.error(`[data-ownership] ${p}`)
    console.error('[data-ownership] decide who owns the table, then update contracts/data-ownership.json')
    return 1
  }
  console.log(`[data-ownership] OK ${observed.size} written tables`)
  return 0
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) process.exit(main())
