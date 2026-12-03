/**
 * Run each Node test file in its own process.
 * `--test-isolation=process` is Node 24+; CI stays on Node 22 to match prod.
 *
 * Each file runs in its own process group with a wall-clock and resident-memory
 * budget, and is SIGKILLed when it exceeds either. A file stuck in native code
 * never runs node:test's SIGTERM handler, so a plain `timeout` cannot stop it,
 * and a runaway allocation can exhaust host memory within minutes.
 *   VM2API_TEST_FILE_TIMEOUT_MS     default 300000
 *   VM2API_TEST_FILE_MAX_RSS_MB     default 4096 (Linux only; 0 disables)
 *   VM2API_TEST_CONCURRENCY         default auto (1 when CI is set); an integer pins it, and it
 *                                   overrides a suite's --concurrency=<n|auto> argument
 *   VM2API_TEST_FILE_RSS_BUDGET_MB  default 512, memory reserved per worker by auto
 *   VM2API_TEST_MEM_RESERVE_MB      default min(4096, 10% of RAM)
 *   VM2API_TEST_TIMINGS_FILE        default node_modules/.cache/vm2api/test-timings.json; 0 disables
 *
 * Auto concurrency is min(cores, half of the memory available right now divided
 * by the per-worker budget). Half, because other jobs share the host and its
 * memory: a full run once took a 62G box down. The budget is a typical file's
 * footprint, not the kill limit above -- most files stay under 200MB -- so on
 * top of it no new file starts while available memory is under the reserve.
 * availableParallelism() already honours a cgroup CPU quota (docker --cpus). CI
 * keeps its explicit setting, and stays serial without one. test:e2e passes
 * --concurrency=1: each of its files boots a whole gateway, and dozens booting
 * at once overrun the harness's 8s readiness wait.
 *
 * Every file ends with one line: its wall time, the peak resident memory of its
 * process group, and its exit status. Those durations are saved, and with more
 * than one worker the next run starts the slowest files first, so a three-minute
 * file is not the last one to begin. Files with no saved duration go first.
 * Above one worker each file's output is buffered and printed when that file
 * exits, so a run stays readable instead of interleaving reporters.
 */
import { spawn } from 'node:child_process'
import { mkdirSync, readdirSync, readFileSync, renameSync, writeFileSync } from 'node:fs'
import os from 'node:os'
import path from 'node:path'

// --concurrency=<n|auto> sets the default for one suite; VM2API_TEST_CONCURRENCY still wins.
const concurrencyFlag = process.argv.find((arg) => arg.startsWith('--concurrency='))?.slice('--concurrency='.length)
const args = process.argv.slice(2).filter((arg) => !arg.startsWith('--concurrency='))
const dir = args[0]
const suffix = args[1] || '.test.mjs'
if (!dir) {
  console.error('usage: node scripts/run-isolated-tests.mjs [--concurrency=<n|auto>] <dir> [suffix] [test-name ...]')
  process.exit(2)
}

const available = readdirSync(dir).filter((name) => name.endsWith(suffix))
const selected = args.slice(2).map((name) => (name.endsWith(suffix) ? name : `${name}${suffix}`))
const missing = selected.filter((name) => !available.includes(name))
if (missing.length) {
  console.error(`unknown test file(s) in ${dir}: ${missing.join(', ')}`)
  process.exit(2)
}

const files = available
  .filter((name) => !selected.length || selected.includes(name))
  .sort()
  .map((name) => path.join(dir, name))

if (!files.length) {
  console.error(`no *${suffix} files in ${dir}`)
  process.exit(2)
}

const repoRoot = path.resolve(import.meta.dirname, '..')
// Saved durations are keyed by path from the repository root, however the directory was spelled.
const timingKey = (file) => path.relative(repoRoot, path.resolve(file))
const timeoutMs = positiveInt(process.env.VM2API_TEST_FILE_TIMEOUT_MS, 300_000)
const maxRssMb = positiveInt(process.env.VM2API_TEST_FILE_MAX_RSS_MB, 4096)
const budgetMb = Math.max(1, positiveInt(process.env.VM2API_TEST_FILE_RSS_BUDGET_MB, 512))
const totalMb = Math.min(os.totalmem(), process.constrainedMemory?.() || Number.POSITIVE_INFINITY) / 2 ** 20
const reserveMb = positiveInt(process.env.VM2API_TEST_MEM_RESERVE_MB, Math.round(Math.min(4096, totalMb / 10)))
const concurrency = Math.min(files.length, resolveConcurrency(process.env.VM2API_TEST_CONCURRENCY || concurrencyFlag))
const timingsFile = resolveTimingsFile(process.env.VM2API_TEST_TIMINGS_FILE)
// One /proc walk costs tens of ms on a busy host: sample faster only when files share the machine.
const pollMs = concurrency > 1 ? 250 : 500

function positiveInt(raw, fallback) {
  if (raw === undefined || raw === '') return fallback
  const value = Number(raw)
  return Number.isInteger(value) && value >= 0 ? value : fallback
}

function resolveConcurrency(raw) {
  if (raw !== undefined && raw !== '' && raw !== 'auto') return Math.max(1, positiveInt(raw, 1))
  if (!raw && process.env.CI) return 1
  const byMemory = Math.floor(memAvailableMb() / 2 / budgetMb)
  return Math.max(1, Math.min(os.availableParallelism(), byMemory))
}

function resolveTimingsFile(raw) {
  if (raw === '0') return null
  if (raw) return path.resolve(raw)
  return path.join(repoRoot, 'node_modules', '.cache', 'vm2api', 'test-timings.json')
}

// MemAvailable on Linux, capped by a cgroup memory limit when the runner is in one.
function memAvailableMb() {
  return (process.availableMemory?.() ?? os.freemem()) / 2 ** 20
}

function loadTimings() {
  if (!timingsFile) return {}
  try {
    const saved = JSON.parse(readFileSync(timingsFile, 'utf8'))
    return saved && typeof saved.files === 'object' && saved.files ? saved.files : {}
  } catch {
    return {}
  }
}

function saveTimings(timings) {
  if (!timingsFile) return
  try {
    mkdirSync(path.dirname(timingsFile), { recursive: true })
    const tmp = `${timingsFile}.${process.pid}.tmp`
    writeFileSync(tmp, `${JSON.stringify({ version: 1, files: timings }, null, 1)}\n`)
    renameSync(tmp, timingsFile)
  } catch (error) {
    console.error(`could not save test timings to ${timingsFile}: ${error.message}`)
  }
}

// One pass over /proc per tick for every running file: process group -> resident MiB.
// Null where /proc is unavailable.
function groupRssMb(pgids) {
  let pids
  try {
    pids = readdirSync('/proc').filter((name) => /^\d+$/.test(name))
  } catch {
    return null
  }
  const kb = new Map()
  for (const pid of pids) {
    try {
      const stat = readFileSync(`/proc/${pid}/stat`, 'utf8')
      const pgid = Number(stat.slice(stat.lastIndexOf(')') + 2).split(' ')[2])
      if (!pgids.has(pgid)) continue
      const match = /^VmRSS:\s+(\d+)/m.exec(readFileSync(`/proc/${pid}/status`, 'utf8'))
      if (match) kb.set(pgid, (kb.get(pgid) ?? 0) + Number(match[1]))
    } catch {}
  }
  return new Map([...kb].map(([pgid, value]) => [pgid, value / 1024]))
}

const inFlight = new Map()
function killGroup(child) {
  try {
    process.kill(-child.pid, 'SIGKILL')
  } catch {}
}
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, () => {
    for (const run of inFlight.values()) killGroup(run.child)
    process.exit(130)
  })
}

let peakTotalRssMb = 0
let lowestAvailableMb = memAvailableMb()
const sampler = setInterval(() => {
  lowestAvailableMb = Math.min(lowestAvailableMb, memAvailableMb())
  if (!inFlight.size) return
  const now = Date.now()
  const rss = groupRssMb(new Set(inFlight.keys()))
  let total = 0
  for (const [pgid, run] of inFlight) {
    const mb = rss?.get(pgid) ?? 0
    total += mb
    run.peakMb = Math.max(run.peakMb, mb)
    if (timeoutMs && now - run.started > timeoutMs) run.stop(`exceeded ${timeoutMs}ms`)
    else if (maxRssMb && mb > maxRssMb) run.stop(`resident memory ${Math.round(mb)}MB exceeded ${maxRssMb}MB`)
  }
  peakTotalRssMb = Math.max(peakTotalRssMb, total)
}, pollMs)
sampler.unref()

function runFile(file) {
  return new Promise((resolve) => {
    // Serial runs keep streaming straight through, so an interrupted run still
    // shows how far the current file got. Concurrent ones cannot.
    const buffered = concurrency > 1
    const child = spawn(process.execPath, ['--test', file], {
      stdio: buffered ? ['ignore', 'pipe', 'pipe'] : 'inherit',
      env: process.env,
      detached: true,
    })
    const run = { child, started: Date.now(), peakMb: 0, reason: null }
    run.stop = (why) => {
      if (run.reason) return
      run.reason = why
      killGroup(child)
    }
    inFlight.set(child.pid, run)
    const chunks = []
    if (buffered) {
      child.stdout.on('data', (chunk) => chunks.push(chunk))
      child.stderr.on('data', (chunk) => chunks.push(chunk))
    }
    child.on('close', (code, signal) => {
      inFlight.delete(child.pid)
      const ms = Date.now() - run.started
      if (buffered) process.stdout.write(Buffer.concat(chunks))
      if (run.reason) console.error(`\n✖ ${file} killed: ${run.reason}`)
      const peak = run.peakMb ? `${Math.round(run.peakMb)}MB` : '-'
      console.log(`── ${file}  ${(ms / 1000).toFixed(1)}s  peak ${peak}  exit ${code ?? signal}`)
      resolve({ file, ms, peakMb: Math.round(run.peakMb), ok: !run.reason && code === 0 })
    })
  })
}

// Wait for memory to come back before adding another file, unless nothing of ours is running.
// Check and claim in one synchronous step: a file only enters inFlight after the caller's await,
// so every worker would otherwise take the "nothing running" exemption at once.
let admitted = 0
async function admit() {
  while (admitted && memAvailableMb() < reserveMb) {
    await new Promise((resolve) => setTimeout(resolve, pollMs))
  }
  admitted += 1
}

const timings = loadTimings()
const queue = [...files]
if (concurrency > 1) {
  const known = (file) => {
    const ms = timings[timingKey(file)]?.ms
    return Number.isFinite(ms) ? ms : Number.POSITIVE_INFINITY
  }
  queue.sort((a, b) => known(b) - known(a) || a.localeCompare(b))
}

console.log(`Running ${files.length}/${available.length} isolated test files, ${concurrency} at a time`)
const started = Date.now()
const results = []
await Promise.all(
  Array.from({ length: concurrency }, async () => {
    for (let file = queue.shift(); file !== undefined; file = queue.shift()) {
      await admit()
      results.push(await runFile(file))
      admitted -= 1
    }
  }),
)
clearInterval(sampler)

for (const { file, ms, peakMb } of results) timings[timingKey(file)] = { ms, peakMb }
saveTimings(timings)

const wallS = ((Date.now() - started) / 1000).toFixed(1)
const slowest = [...results].sort((a, b) => b.ms - a.ms).slice(0, 5)
console.log(
  `\n${results.length} files in ${wallS}s with ${concurrency} worker(s); ` +
    `peak resident memory of all files together ${Math.round(peakTotalRssMb)}MB, ` +
    `lowest available memory ${Math.round(lowestAvailableMb)}MB`,
)
console.log(`slowest: ${slowest.map(({ file, ms }) => `${path.basename(file)} ${(ms / 1000).toFixed(1)}s`).join(', ')}`)

const failures = results
  .filter(({ ok }) => !ok)
  .map(({ file }) => file)
  .sort()
if (failures.length) {
  // Every file above prints its own output, so the per-file stdio is far more than
  // one CI screen. List the failing files at the end to make the log actionable.
  console.error(`\n${failures.length}/${files.length} isolated test file(s) failed:`)
  for (const file of failures) console.error(`  - ${file}`)
  process.exit(1)
}
