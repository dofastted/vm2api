import { readdirSync, readFileSync, writeFileSync } from 'node:fs'
import path from 'node:path'

const DEFAULT = { ms: 120_000, rssMb: 1024 }
const OLD_LIMIT_MS = 300_000
const repoRoot = path.resolve(import.meta.dirname, '../..')
const dir = process.argv[2]
if (!dir) {
  console.error('usage: node tools/test/test-budgets.mjs <dir> [timings.json]')
  process.exit(2)
}
const timingsFile = path.resolve(
  process.argv[3] || path.join(repoRoot, 'node_modules', '.cache', 'vm2api', 'test-timings.json'),
)
const timings = JSON.parse(readFileSync(timingsFile, 'utf8')).files ?? {}
const roundUp = (value, step) => Math.ceil(value / step) * step

const files = {}
let missing = 0
const killed = []
for (const name of readdirSync(dir)
  .filter((n) => n.endsWith('.test.mjs'))
  .sort()) {
  const t = timings[path.relative(repoRoot, path.resolve(dir, name))]
  if (!t) {
    missing += 1
    continue
  }
  if (t.killed || t.ms >= OLD_LIMIT_MS - 1000) {
    killed.push(`${name} (${t.killed || 'near the old 300s limit'})`)
    continue
  }
  const entry = {}
  const ms = Math.min(OLD_LIMIT_MS, roundUp(t.ms * 5, 10_000))
  if (ms > DEFAULT.ms) entry.ms = ms
  const rssMb = Math.min(4096, roundUp((t.peakMb || 0) * 2, 128))
  if (rssMb > DEFAULT.rssMb) entry.rssMb = rssMb
  if (Object.keys(entry).length) files[name] = entry
}

const out = path.join(dir, 'budgets.json')
writeFileSync(out, `${JSON.stringify({ default: DEFAULT, files }, null, 2)}\n`)
console.log(
  `wrote ${out}: ${Object.keys(files).length} files above the default${missing ? `, ${missing} without timings` : ''}`,
)
if (killed.length) console.log(`left on the default, killed when timed:\n  ${killed.join('\n  ')}`)
