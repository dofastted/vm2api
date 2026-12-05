/**
 * One-shot writable SQLite worker for periodic request-log retention cleanup.
 *
 * Keeps DELETEs, debug trimming, WAL checkpointing, and PRAGMA optimize off
 * the main event loop so HDD fsync stalls never freeze HTTP/SSE or proxy probes.
 */
import { parentPort, workerData } from 'node:worker_threads'
import { DatabaseSync } from 'node:sqlite'
import { UsageLogsRepo } from './repos/usage-logs-repo.mjs'

const { dbPath, opts = {}, attemptsCutoff = null } = workerData || {}
let db = null

try {
  db = new DatabaseSync(dbPath)
  db.exec('PRAGMA synchronous = NORMAL')
  db.exec('PRAGMA busy_timeout = 5000')
  db.exec('PRAGMA foreign_keys = ON')
  const repo = new UsageLogsRepo(db)
  const result = repo.cleanup(opts)
  let attemptsDeleted = 0
  if (attemptsCutoff) {
    try {
      attemptsDeleted = Number(
        db.prepare('DELETE FROM request_attempts WHERE started_at < ?').run(attemptsCutoff).changes || 0,
      )
    } catch {}
  }
  parentPort.postMessage({ ok: true, result: { ...result, request_attempts: attemptsDeleted } })
} catch (err) {
  parentPort.postMessage({ ok: false, error: String(err?.message || err) })
} finally {
  try {
    db?.close()
  } catch {}
}
