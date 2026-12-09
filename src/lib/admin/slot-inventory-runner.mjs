/**
 * Panel side of the read-only slot inventory (scripts/slot-inventory.mjs).
 *
 *   GET /api/panel/lifecycle/reconcile         last report (404 before the first run) + `running`
 *   GET /api/panel/lifecycle/reconcile?run=1   start a run in the background → 202; poll the GET
 *
 * The leader also runs it every 5 minutes through the reconciler (src/lib/vm/slot-reconciler.mjs),
 * which adds per-item `seen_count` / `confirmed` / `fixable` / `fixed` and a `reconcile` block.
 *
 * The inventory runs as a child process (`scripts/slot-inventory.mjs --json`) so its
 * docker listings and full-table reads never block the control-plane event loop. One
 * run at a time. The report is written to `<data>/slot-inventory/last.json`, so both
 * colors and a restarted process answer with the same last result.
 */
import { execFile } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'

const RUN_TIMEOUT_MS = 5 * 60_000

export function createSlotInventoryRunner({ projectRoot, dataDir, env = process.env, exec = execFile } = {}) {
  const file = path.join(dataDir, 'slot-inventory', 'last.json')
  let inflight = null
  let lastError = null

  function readLast() {
    try {
      return JSON.parse(fs.readFileSync(file, 'utf8'))
    } catch {
      return null
    }
  }

  function save(report) {
    fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 })
    fs.writeFileSync(`${file}.tmp`, JSON.stringify(report), { mode: 0o600 })
    fs.renameSync(`${file}.tmp`, file)
  }

  function start() {
    if (inflight) return inflight
    const script = path.join(projectRoot, 'scripts', 'slot-inventory.mjs')
    const startedAt = Date.now()
    inflight = new Promise((resolve) => {
      exec(
        process.execPath,
        [script, `--root=${projectRoot}`, `--data-dir=${dataDir}`, '--json'],
        { env, timeout: RUN_TIMEOUT_MS, maxBuffer: 128 * 1024 * 1024 },
        (error, stdout, stderr) => {
          try {
            if (error) throw new Error(String(stderr || error.message).slice(0, 500))
            const report = JSON.parse(stdout)
            report.duration_ms = Date.now() - startedAt
            save(report)
            lastError = null
          } catch (e) {
            lastError = { message: e.message, at: new Date().toISOString() }
          }
          resolve()
        },
      )
    }).finally(() => {
      inflight = null
    })
    return inflight
  }

  return {
    readLast,
    save,
    start,
    get running() {
      return Boolean(inflight)
    },
    get lastError() {
      return lastError
    },
  }
}

/** Route handler; returns true when it answered. */
export async function handleSlotInventoryRoute({ req, res, url, json, runner, reconciler = null }) {
  if (req.method !== 'GET' || url.pathname !== '/api/panel/lifecycle/reconcile') return false
  if (url.searchParams.get('run') === '1') {
    void (reconciler ? reconciler.runNow() : runner.start())
    json(res, 202, { ok: true, data: { running: true }, message: '已开始盘点（只读），稍后 GET 本接口取结果' })
    return true
  }
  const last = runner.readLast()
  if (!last) {
    json(res, 404, {
      ok: false,
      error: {
        code: 'inventory_not_run',
        message: '还没有盘点结果，加 ?run=1 开始一次（只读）',
        running: runner.running,
        last_error: runner.lastError,
      },
    })
    return true
  }
  json(res, 200, {
    ok: true,
    data: last,
    running: reconciler ? reconciler.running : runner.running,
    last_error: runner.lastError,
    last_tick: reconciler?.lastTick ?? null,
  })
  return true
}
