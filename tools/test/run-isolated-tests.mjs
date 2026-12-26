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
 * A budgets.json next to the test files replaces both defaults file by file, so a file
 * that turns twice as slow, or starts hanging, fails here instead of quietly stretching
 * every run: {"default": {"ms", "rssMb"}, "files": {"<name>.test.mjs": {"ms", "rssMb"}}}.
 * tools/test/test-budgets.mjs writes it from the saved timings. Either environment variable,
 * when set, still overrides every file.
 *   VM2API_TEST_CONCURRENCY         default auto (1 when CI is set); an integer pins it, and it
 *                                   overrides a suite's --concurrency=<n|auto> argument
 *   VM2API_TEST_FILE_RSS_BUDGET_MB  default 512, memory reserved per worker by auto
 *   VM2API_TEST_MEM_RESERVE_MB      default min(4096, 10% of RAM)
 *   VM2API_TEST_TIMINGS_FILE        default node_modules/.cache/vm2api/test-timings.json; 0 disables
 *
 * Auto concurrency is min(half the cores, half of the memory available right now divided
 * by the per-worker budget). Half, because other jobs share the host and its
 * memory: a full run once took a 62G box down. The budget is a typical file's
 * footprint, not the kill limit above -- most files stay under 200MB -- so on
 * top of it no new file starts while available memory is under the reserve.
 * availableParallelism() already honours a cgroup CPU quota (docker --cpus). CI
 * keeps its explicit setting, and stays serial without one. test:e2e passes
 * --concurrency=1: each of its files boots a whole gateway, and dozens booting
 * at once overrun the harness's 8s readiness wait.
 *
 * Temporary files. Each file gets its own TMPDIR, <tmp>/vt-<random>/<n>, removed
 * when the file ends, and the whole run directory goes when the run ends. The runner
 * holds an flock on <run directory>/.lock for its whole life (through a `flock … cat`
 * helper that exits when the runner's pipe closes, however the runner died). A runner
 * killed outright leaves its directory behind; the next run kills the processes still
 * tagged with it and removes every run directory whose lock is free. Liveness is the
 * lock, never a pid: a runner in a container is pid 1 there, and the host and the
 * container cannot see each other's pids. A directory without a lock file (no flock
 * binary, or one being set up right now) is left alone. Tests create well over a
 * thousand temporary directories and most never remove them: before this, runs on a
 * shared host left thousands of them in /dev/shm.
 *
 * Leftovers. A file fails when, after its test process exits,
 *   - a process it started is still running (found by the VM2API_TEST_FILE tag in
 *     its environment, so a daemon that left the process group is found too), or
 *   - it created something directly in /tmp, /dev/shm or the outer TMPDIR instead of
 *     under its own TMPDIR (an entry created while the file ran whose name stem
 *     appears in the file's source).
 * Leftover processes are killed. Stray entries are only reported, and removed only
 * when CI is set: on a shared host another job may be running the same test by hand
 * and using an entry of the same name, so the check can blame the wrong file for it,
 * and must not delete it. CI owns its machine and is exact. A container whose mounts
 * point into the run's temporary directory is reported at the end.
 *
 * Every file ends with one line: its wall time, CPU time (user+sys of the file and
 * everything it waited for), the peak resident memory of its process group, and its
 * exit status. Those figures are saved, and with more than one worker the next run
 * starts the slowest files first, so a three-minute file is not the last one to
 * begin. Files with no saved duration go first. Above one worker each file's output
 * is buffered and printed when that file exits, so a run stays readable instead of
 * interleaving reporters.
 */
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

// --concurrency=<n|auto> sets the default for one suite; VM2API_TEST_CONCURRENCY still wins.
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

// A full run takes one of the machine-wide check slots shared with other checkouts and
// repositories (tools/test/check-slot.sh), and queues for it when they are all in use. A few
// named files go straight through. CI owns its machine and never queues.
const SLOT_MIN_FILES = 50
if (
  files.length >= SLOT_MIN_FILES &&
  !process.env.CI &&
  !process.env.VM2API_CHECK_SLOT_HELD &&
  process.platform === 'linux'
) {
  // The queue and the run it starts are their own process group, so a signal to this
  // process reaches all of it. A SIGKILL cannot be passed on: the run also holds the read
  // end of a pipe from this process (fd 3), and stops when that closes.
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
    // No bash, or it could not start: run without a slot, as check-slot.sh does without flock.
    gate.on('error', (error) => {
      console.error(`could not queue for a check slot (${error.message}); running without one`)
      for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) process.off(signal, forward)
      resolve(null)
    })
    gate.on('exit', (code, signal) => resolve(code ?? 128 + (os.constants.signals[signal] ?? 0)))
  })
  if (status !== null) process.exit(status)
}

// Started by the queue above: stop, as on SIGTERM, when the process that queued goes away.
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
// Saved durations are keyed by path from the repository root, however the directory was spelled.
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
// One /proc walk costs tens of ms on a busy host: sample faster only when files share the machine.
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
  // A budget for a file that no longer exists is a stale entry: say so rather than carry it.
  const stale = Object.keys(parsed.files ?? {}).filter((name) => !available.includes(name))
  if (stale.length) {
    console.error(`${budgetsFile} lists files that do not exist: ${stale.join(', ')}`)
    process.exit(2)
  }
  return parsed
}

// The wall-clock and memory limits for one file: an environment override, else its own budget,
// else the budget file's default, else the global defaults.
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
  // Half the cores: past that the full suite barely gets faster (on 64 cores, 4 workers 302s,
  // 8 212s, 16 208s, 32 157s, bounded by the slowest file), and two runs holding the two
  // machine-wide check slots then fit in the machine together.
  return Math.max(1, Math.min(Math.floor(os.availableParallelism() / 2), byMemory))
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

function procPids() {
  try {
    return readdirSync('/proc').filter((name) => /^\d+$/.test(name))
  } catch {
    return null
  }
}

// One pass over /proc per tick for every running file: process group -> resident MiB.
// Null where /proc is unavailable.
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

// Live processes carrying VM2API_TEST_FILE=<tag> in their environment, zombies excluded.
// Only our own processes' environments are readable, and only ours can carry the tag.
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

// ── temporary directories ────────────────────────────────────────────────────────────
// Short on purpose: tests put Unix sockets below it, and those paths are capped at 107 bytes.
const outerTmp = os.tmpdir()
// No pid in the name: it is not needed to tell a live run, and every byte counts here
// (gemini-host keeps its socket paths under 96 bytes). The name is claimed by mkdir.
const RUN_DIR = /^vt-[0-9a-f]{6}$/
let runRoot

// True only when the run directory's lock file exists and nobody holds it. No lock file,
// no flock binary, or any other doubt: treat the runner as alive and leave it be.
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

// Hold <runRoot>/.lock until this process dies, however it dies: the helper's stdin is our
// pipe, so `cat` sees end of file and exits when we do, and the lock goes with it.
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

// Test processes left by runners that were killed outright. Each is tagged with its TMPDIR,
// <run directory>/<n>; it is an orphan when that run directory is gone or its lock is free.
// Only processes in our own mount namespace count: for those "gone" means gone for them too,
// whereas a run in a container with its own /tmp may still be live. A runner in a container
// that sweeps a dead host run's directory cannot see the host's processes, so this does not
// depend on the directory still being there.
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

// Directories of runners that were killed outright: nothing else removes them.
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

// Where a test that ignores TMPDIR could still leave things.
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
// "kin-sticky-Ab12Cd" -> "kin-sticky-": the part a test writes literally.
function nameStem(name) {
  const cut = Math.max(name.lastIndexOf('-'), name.lastIndexOf('_'), name.lastIndexOf('.'))
  return cut >= 3 ? name.slice(0, cut + 1) : null
}

// Entries that appeared in a watched directory during [from, to], with their owner and time.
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

// Containers whose mounts point into this run's temporary directory. Best effort: no docker, no check.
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

// ── running files ────────────────────────────────────────────────────────────────────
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

// `times` from the shell that waited for node: user and system CPU of node and of
// every process it waited for, which is all of a well-behaved test file.
function parseTimes(text) {
  const line = text.trim().split('\n')[1]
  const parts = [...(line ?? '').matchAll(/(\d+)m([\d.]+)s/g)].map((m) => Number(m[1]) * 60 + Number(m[2]))
  return parts.length === 2 ? parts[0] + parts[1] : null
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))
let fileIndex = 0
function runFile(file) {
  return new Promise((resolve) => {
    // Serial runs keep streaming straight through, so an interrupted run still
    // shows how far the current file got. Concurrent ones cannot.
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
    // 'exit', not 'close': a stray process holding our pipes would hold 'close' forever.
    child.on('exit', async (code, signal) => {
      const ended = Date.now()
      const ms = ended - run.started
      inFlight.delete(child.pid)
      // Whatever is still tagged after the file's own process exited was left behind.
      // A moment's grace for processes that were already on their way out.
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
      // Give the pipes a moment to drain now that nothing can hold them.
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

const containers = strayContainers()
removeTree(runRoot)

// A killed file's figures say where it was stopped, not what it needs: marked, so
// tools/test/test-budgets.mjs never derives a budget from them.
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
  // Every file above prints its own output, so the per-file stdio is far more than
  // one CI screen. List the failing files at the end to make the log actionable.
  console.error(`\n${failures.length}/${files.length} isolated test file(s) failed:`)
  for (const file of failures) console.error(`  - ${file}`)
}
if (failures.length || containers.length) process.exit(1)
