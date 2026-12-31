import { execFileSync, spawn } from 'node:child_process'
import { randomBytes } from 'node:crypto'
import {
  existsSync,
  lstatSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  readlinkSync,
  renameSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'

const concurrencyFlag = process.argv.find((arg) => arg.startsWith('--concurrency='))?.slice('--concurrency='.length)
const args = process.argv.slice(2).filter((arg) => !arg.startsWith('--concurrency='))
const dir = args[0]
const suffix = args[1] || '.test.mjs'
if (!dir) {
  console.error('usage: node tools/test/run-isolated-tests.mjs [--concurrency=<n|auto>] <dir> [suffix] [test-name ...]')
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

const SLOT_MIN_FILES = 50
if (
  files.length >= SLOT_MIN_FILES &&
  !process.env.CI &&
  !process.env.VM2API_CHECK_SLOT_HELD &&
  process.platform === 'linux'
) {
  const status = await new Promise((resolve) => {
    const gate = spawn(
      'bash',
      [
        path.join(import.meta.dirname, 'check-slot.sh'),
        `vm2api ${path.basename(dir)}`,
        process.execPath,
        ...process.execArgv,
        ...process.argv.slice(1),
      ],
      {
        stdio: ['inherit', 'inherit', 'inherit', 'pipe'],
        env: { ...process.env, VM2API_CHECK_SLOT_HELD: '1', VM2API_CHECK_SLOT_PARENT_FD: '3' },
        detached: true,
      },
    )
    const forward = (signal) => {
      try {
        process.kill(-gate.pid, signal)
      } catch {}
    }
    for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) process.on(signal, forward)
    gate.on('error', (error) => {
      console.error(`could not queue for a check slot (${error.message}); running without one`)
      for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) process.off(signal, forward)
      resolve(null)
    })
    gate.on('exit', (code, signal) => resolve(code ?? 128 + (os.constants.signals[signal] ?? 0)))
  })
  if (status !== null) process.exit(status)
}

if (process.env.VM2API_CHECK_SLOT_PARENT_FD) {
  const fd = Number(process.env.VM2API_CHECK_SLOT_PARENT_FD)
  delete process.env.VM2API_CHECK_SLOT_PARENT_FD
  try {
    const parent = new net.Socket({ fd, readable: true, writable: false })
    parent.on('error', () => {})
    parent.on('close', () => process.kill(process.pid, 'SIGTERM'))
    parent.resume()
    parent.unref()
  } catch {}
}

const repoRoot = path.resolve(import.meta.dirname, '../..')
const timingKey = (file) => path.relative(repoRoot, path.resolve(file))
const timeoutMs = positiveInt(process.env.VM2API_TEST_FILE_TIMEOUT_MS, 300_000)
const maxRssMb = positiveInt(process.env.VM2API_TEST_FILE_MAX_RSS_MB, 4096)
const budgetsFile = path.join(dir, 'budgets.json')
const budgets = loadBudgets()
const budgetMb = Math.max(1, positiveInt(process.env.VM2API_TEST_FILE_RSS_BUDGET_MB, 512))
const totalMb = Math.min(os.totalmem(), process.constrainedMemory?.() || Number.POSITIVE_INFINITY) / 2 ** 20
const reserveMb = positiveInt(process.env.VM2API_TEST_MEM_RESERVE_MB, Math.round(Math.min(4096, totalMb / 10)))
const concurrency = Math.min(files.length, resolveConcurrency(process.env.VM2API_TEST_CONCURRENCY || concurrencyFlag))
const timingsFile = resolveTimingsFile(process.env.VM2API_TEST_TIMINGS_FILE)
const pollMs = concurrency > 1 ? 250 : 500
const uid = process.getuid?.()

function positiveInt(raw, fallback) {
  if (raw === undefined || raw === '') return fallback
  const value = Number(raw)
  return Number.isInteger(value) && value >= 0 ? value : fallback
}

function loadBudgets() {
  let raw
  try {
    raw = readFileSync(budgetsFile, 'utf8')
  } catch (error) {
    if (error.code === 'ENOENT') return null
    throw error
  }
  const parsed = JSON.parse(raw)
  const stale = Object.keys(parsed.files ?? {}).filter((name) => !available.includes(name))
  if (stale.length) {
    console.error(`${budgetsFile} lists files that do not exist: ${stale.join(', ')}`)
    process.exit(2)
  }
  return parsed
}

function budgetOf(file) {
  const own = budgets?.files?.[path.basename(file)] ?? {}
  const fallback = budgets?.default ?? {}
  return {
    ms: process.env.VM2API_TEST_FILE_TIMEOUT_MS ? timeoutMs : (own.ms ?? fallback.ms ?? timeoutMs),
    rssMb: process.env.VM2API_TEST_FILE_MAX_RSS_MB ? maxRssMb : (own.rssMb ?? fallback.rssMb ?? maxRssMb),
  }
}

function resolveConcurrency(raw) {
  if (raw !== undefined && raw !== '' && raw !== 'auto') return Math.max(1, positiveInt(raw, 1))
  if (!raw && process.env.CI) return 1
  const byMemory = Math.floor(memAvailableMb() / 2 / budgetMb)
  return Math.max(1, Math.min(Math.floor(os.availableParallelism() / 2), byMemory))
}

function resolveTimingsFile(raw) {
  if (raw === '0') return null
  if (raw) return path.resolve(raw)
  return path.join(repoRoot, 'node_modules', '.cache', 'vm2api', 'test-timings.json')
}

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

function procPids() {
  try {
    return readdirSync('/proc').filter((name) => /^\d+$/.test(name))
  } catch {
    return null
  }
}

function groupRssMb(pgids) {
  const pids = procPids()
  if (!pids) return null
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

function taggedProcesses(tag) {
  const needle = `\0VM2API_TEST_FILE=${tag}\0`
  const found = []
  for (const pid of procPids() ?? []) {
    if (Number(pid) === process.pid) continue
    try {
      if (!`\0${readFileSync(`/proc/${pid}/environ`, 'latin1')}`.includes(needle)) continue
      const stat = readFileSync(`/proc/${pid}/stat`, 'utf8')
      if (stat.slice(stat.lastIndexOf(')') + 2, stat.lastIndexOf(')') + 3) === 'Z') continue
      const cmd = readFileSync(`/proc/${pid}/cmdline`, 'utf8').split('\0').join(' ').trim().slice(0, 160)
      found.push({ pid: Number(pid), cmd })
    } catch {}
  }
  return found
}

const outerTmp = os.tmpdir()
const RUN_DIR = /^vt-[0-9a-f]{6}$/
let runRoot

function runnerGone(runDir) {
  const lock = path.join(runDir, '.lock')
  if (!existsSync(lock)) return false
  try {
    execFileSync('flock', ['-n', lock, 'true'], { stdio: 'ignore', timeout: 5000 })
    return true
  } catch {
    return false
  }
}

async function holdRunLock() {
  return new Promise((resolve) => {
    let holder
    try {
      holder = spawn('flock', ['-o', path.join(runRoot, '.lock'), 'sh', '-c', 'echo held; exec cat >/dev/null'], {
        stdio: ['pipe', 'pipe', 'ignore'],
      })
    } catch {
      resolve(false)
      return
    }
    holder.on('error', () => resolve(false))
    holder.stdout.once('data', () => {
      holder.unref()
      holder.stdin.unref?.()
      holder.stdout.unref?.()
      resolve(true)
    })
  })
}

function sweepOrphanProcesses() {
  let ownNs
  try {
    ownNs = readlinkSync('/proc/self/ns/mnt')
  } catch {
    return
  }
  for (const pid of procPids() ?? []) {
    if (Number(pid) === process.pid) continue
    try {
      const tag = /(?:^|\0)VM2API_TEST_FILE=([^\0]*)/.exec(readFileSync(`/proc/${pid}/environ`, 'latin1'))?.[1]
      if (!tag || !/\/vt-[0-9a-f]{6}\/\d+$/.test(tag)) continue
      if (readlinkSync(`/proc/${pid}/ns/mnt`) !== ownNs) continue
      const runDir = path.dirname(tag)
      if (existsSync(runDir) && !runnerGone(runDir)) continue
      process.kill(Number(pid), 'SIGKILL')
    } catch {}
  }
}

function sweepStaleRunRoots() {
  let names = []
  try {
    names = readdirSync(outerTmp)
  } catch {}
  for (const name of names) {
    if (!RUN_DIR.test(name)) continue
    const full = path.join(outerTmp, name)
    try {
      if (uid !== undefined && lstatSync(full).uid !== uid) continue
    } catch {
      continue
    }
    if (!runnerGone(full)) continue
    removeTree(full)
  }
}

function removeTree(target) {
  try {
    rmSync(target, { recursive: true, force: true, maxRetries: 3 })
  } catch (error) {
    console.error(`could not remove ${target}: ${error.message}`)
  }
}

const watchedDirs = [...new Set([outerTmp, '/tmp', '/dev/shm'].map((d) => path.resolve(d)))].filter((d) => {
  try {
    return lstatSync(d).isDirectory()
  } catch {
    return false
  }
})
function listNames(d) {
  try {
    return readdirSync(d)
  } catch {
    return []
  }
}
const before = new Map(watchedDirs.map((d) => [d, new Set(listNames(d))]))
function nameStem(name) {
  const cut = Math.max(name.lastIndexOf('-'), name.lastIndexOf('_'), name.lastIndexOf('.'))
  return cut >= 3 ? name.slice(0, cut + 1) : null
}

function newOuterEntries(from, to) {
  const found = []
  for (const d of watchedDirs) {
    const seen = before.get(d)
    for (const name of listNames(d)) {
      if (seen.has(name) || RUN_DIR.test(name)) continue
      const full = path.join(d, name)
      try {
        const st = lstatSync(full)
        if (uid !== undefined && st.uid !== uid) continue
        const born = Math.min(st.birthtimeMs || Number.POSITIVE_INFINITY, st.ctimeMs)
        if (born < from - 1000 || born > to + 1000) continue
        found.push(full)
      } catch {}
    }
  }
  return found
}

function strayEntriesOf(file, from, to) {
  let source = ''
  try {
    source = readFileSync(file, 'utf8')
  } catch {
    return []
  }
  return newOuterEntries(from, to).filter((full) => {
    const stem = nameStem(path.basename(full))
    return stem && stem.length >= 5 && source.includes(stem)
  })
}

function strayContainers() {
  try {
    const ids = execFileSync('docker', ['ps', '-aq', '--no-trunc'], { encoding: 'utf8', timeout: 5000 })
      .split('\n')
      .filter(Boolean)
    if (!ids.length) return []
    const rows = execFileSync(
      'docker',
      ['inspect', '--format', '{{.Name}} {{range .Mounts}}{{.Source}} {{end}}', ...ids],
      { encoding: 'utf8', timeout: 10_000 },
    )
    return rows
      .split('\n')
      .filter((row) => row.includes(`${runRoot}/`))
      .map((row) => row.split(' ')[0].replace(/^\//, ''))
  } catch {
    return []
  }
}

sweepOrphanProcesses()
sweepStaleRunRoots()
mkdirSync(outerTmp, { recursive: true })
for (;;) {
  runRoot = path.join(outerTmp, `vt-${randomBytes(3).toString('hex')}`)
  try {
    mkdirSync(runRoot, { mode: 0o700 })
    break
  } catch (error) {
    if (error.code !== 'EEXIST') throw error
  }
}
if (!(await holdRunLock())) {
  console.error(`could not hold ${runRoot}/.lock (no flock?): a run killed outright will leave its directory behind`)
}

const inFlight = new Map()
function killGroup(child) {
  try {
    process.kill(-child.pid, 'SIGKILL')
  } catch {}
}
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, () => {
    for (const run of inFlight.values()) {
      killGroup(run.child)
      for (const { pid } of taggedProcesses(run.tag)) {
        try {
          process.kill(pid, 'SIGKILL')
        } catch {}
      }
    }
    removeTree(runRoot)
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
    const { ms, rssMb } = run.budget
    const where = budgets ? ` (budget in ${path.relative(repoRoot, budgetsFile)})` : ''
    if (ms && now - run.started > ms) run.stop(`exceeded ${ms}ms${where}`)
    else if (rssMb && mb > rssMb) run.stop(`resident memory ${Math.round(mb)}MB exceeded ${rssMb}MB${where}`)
  }
  peakTotalRssMb = Math.max(peakTotalRssMb, total)
}, pollMs)
sampler.unref()

function parseTimes(text) {
  const line = text.trim().split('\n')[1]
  const parts = [...(line ?? '').matchAll(/(\d+)m([\d.]+)s/g)].map((m) => Number(m[1]) * 60 + Number(m[2]))
  return parts.length === 2 ? parts[0] + parts[1] : null
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))
let fileIndex = 0
function runFile(file) {
  return new Promise((resolve) => {
    const buffered = concurrency > 1
    const tmp = path.join(runRoot, String(fileIndex++))
    mkdirSync(tmp, { mode: 0o700 })
    const tag = tmp
    const child = spawn('/bin/sh', ['-c', '"$0" "$@"; s=$?; times >&3; exit $s', process.execPath, '--test', file], {
      stdio: [buffered ? 'ignore' : 'inherit', buffered ? 'pipe' : 'inherit', buffered ? 'pipe' : 'inherit', 'pipe'],
      env: { ...process.env, TMPDIR: tmp, VM2API_TEST_FILE: tag },
      detached: true,
    })
    const run = { child, tag, budget: budgetOf(file), started: Date.now(), peakMb: 0, reason: null }
    run.stop = (why) => {
      if (run.reason) return
      run.reason = why
      killGroup(child)
    }
    inFlight.set(child.pid, run)
    const chunks = []
    let times = ''
    if (buffered) {
      child.stdout.on('data', (chunk) => chunks.push(chunk))
      child.stderr.on('data', (chunk) => chunks.push(chunk))
    }
    child.stdio[3].on('data', (chunk) => {
      times += chunk
    })
    child.on('exit', async (code, signal) => {
      const ended = Date.now()
      const ms = ended - run.started
      inFlight.delete(child.pid)
      let left = taggedProcesses(tag)
      if (left.length) {
        await sleep(300)
        left = taggedProcesses(tag)
      }
      killGroup(child)
      for (const { pid } of left) {
        try {
          process.kill(pid, 'SIGKILL')
        } catch {}
      }
      const stray = strayEntriesOf(file, run.started, ended)
      if (process.env.CI) for (const entry of stray) removeTree(entry)
      await Promise.race([
        Promise.all(
          [child.stdout, child.stderr, child.stdio[3]]
            .filter(Boolean)
            .map((s) => (s.readableEnded || s.destroyed ? null : new Promise((r) => s.once('close', r)))),
        ),
        sleep(2000),
      ])
      removeTree(tmp)
      if (buffered) process.stdout.write(Buffer.concat(chunks))
      if (run.reason) console.error(`\n✖ ${file} killed: ${run.reason}`)
      for (const { pid, cmd } of left) console.error(`✖ ${file} left process ${pid} running: ${cmd}`)
      for (const entry of stray) {
        console.error(`✖ ${file} left ${entry} outside its TMPDIR${process.env.CI ? ' (removed)' : ''}`)
      }
      const cpuS = parseTimes(times)
      const peak = run.peakMb ? `${Math.round(run.peakMb)}MB` : '-'
      const cpu = cpuS === null ? '-' : `${cpuS.toFixed(1)}s`
      console.log(`── ${file}  ${(ms / 1000).toFixed(1)}s  cpu ${cpu}  peak ${peak}  exit ${code ?? signal}`)
      resolve({
        file,
        ms,
        cpuMs: cpuS === null ? null : Math.round(cpuS * 1000),
        peakMb: Math.round(run.peakMb),
        killed: run.reason,
        ok: !run.reason && code === 0 && !left.length && !stray.length,
      })
    })
  })
}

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

const containers = strayContainers()
removeTree(runRoot)

for (const { file, ms, cpuMs, peakMb, killed } of results) {
  timings[timingKey(file)] = killed ? { ms, cpuMs, peakMb, killed } : { ms, cpuMs, peakMb }
}
saveTimings(timings)

const wallS = ((Date.now() - started) / 1000).toFixed(1)
const cpuTotalS = results.reduce((sum, { cpuMs }) => sum + (cpuMs ?? 0), 0) / 1000
const slowest = [...results].sort((a, b) => b.ms - a.ms).slice(0, 5)
console.log(
  `\n${results.length} files in ${wallS}s with ${concurrency} worker(s), ${cpuTotalS.toFixed(0)} CPU seconds; ` +
    `peak resident memory of all files together ${Math.round(peakTotalRssMb)}MB, ` +
    `lowest available memory ${Math.round(lowestAvailableMb)}MB`,
)
console.log(`slowest: ${slowest.map(({ file, ms }) => `${path.basename(file)} ${(ms / 1000).toFixed(1)}s`).join(', ')}`)

if (containers.length) {
  console.error(`\n✖ containers still mounting this run's temporary files: ${containers.join(', ')}`)
}
const failures = results
  .filter(({ ok }) => !ok)
  .map(({ file }) => file)
  .sort()
if (failures.length) {
  console.error(`\n${failures.length}/${files.length} isolated test file(s) failed:`)
  for (const file of failures) console.error(`  - ${file}`)
}
if (failures.length || containers.length) process.exit(1)
