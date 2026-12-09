/**
 * Panel side of the read-only slot inventory (scripts/slot-inventory.mjs).
 *
 *   GET /api/panel/lifecycle/reconcile         last report (404 before the first run)
 *   GET /api/panel/lifecycle/reconcile?run=1   run now, wait, return the report
 *
 * The inventory runs as a child process (`scripts/slot-inventory.mjs --json`) so
 * its docker listings and full-table reads never block the control-plane event
 * loop. One run at a time; concurrent callers share it. Nothing here writes.
 */
import { execFile } from 'node:child_process'
import path from 'node:path'

const RUN_TIMEOUT_MS = 5 * 60_000

export function createSlotInventoryRunner({ projectRoot, baseUrl = null, env = process.env, exec = execFile } = {}) {
  let last = null
  let inflight = null

  function runOnce() {
    if (inflight) return inflight
    const script = path.join(projectRoot, 'scripts', 'slot-inventory.mjs')
    const args = [script, `--root=${projectRoot}`, '--json']
    if (baseUrl) args.push(`--panel-url=${baseUrl}`)
    const startedAt = Date.now()
    inflight = new Promise((resolve, reject) => {
      exec(
        process.execPath,
        args,
        { env, timeout: RUN_TIMEOUT_MS, maxBuffer: 128 * 1024 * 1024 },
        (error, stdout, stderr) => {
          if (error) {
            reject(
              Object.assign(new Error(String(stderr || error.message).slice(0, 500)), { code: 'inventory_failed' }),
            )
            return
          }
          try {
            const report = JSON.parse(stdout)
            report.duration_ms = Date.now() - startedAt
            last = report
            resolve(report)
          } catch (e) {
            reject(Object.assign(new Error(`bad inventory output: ${e.message}`), { code: 'inventory_failed' }))
          }
        },
      )
    }).finally(() => {
      inflight = null
    })
    return inflight
  }

  return {
    get last() {
      return last
    },
    get running() {
      return Boolean(inflight)
    },
    runOnce,
  }
}

/** Route handler; returns true when it answered. */
export async function handleSlotInventoryRoute({ req, res, url, json, runner }) {
  if (req.method !== 'GET' || url.pathname !== '/api/panel/lifecycle/reconcile') return false
  if (url.searchParams.get('run') === '1') {
    try {
      const report = await runner.runOnce()
      json(res, 200, { ok: true, data: report })
    } catch (e) {
      json(res, 500, { ok: false, error: { code: e.code || 'inventory_failed', message: e.message } })
    }
    return true
  }
  if (!runner.last) {
    json(res, 404, {
      ok: false,
      error: {
        code: 'inventory_not_run',
        message: '还没有盘点结果，加 ?run=1 立即跑一次（只读）',
        running: runner.running,
      },
    })
    return true
  }
  json(res, 200, { ok: true, data: runner.last, running: runner.running })
  return true
}
