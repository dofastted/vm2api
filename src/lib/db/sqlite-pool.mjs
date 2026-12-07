/**
 * Off-main-thread PostgreSQL read pool for panel scans.
 *
 * `readAll()` executes directly on the native async `pg.Pool`;
 * `usageRead()` runs in `pg-read-worker.mjs` threads sharing `pg-sync-worker`'s
 * async connection pool, keeping the event loop completely non-blocking.
 */
import { availableParallelism } from 'node:os'
import { Worker } from 'node:worker_threads'
import { sanitizePgParams, translateSqliteToPg } from './pg/sql-compat.mjs'

const pgReadWorkerUrl = new URL('./pg/pg-read-worker.mjs', import.meta.url)
const MAX_READERS = 4
const EMBEDDED_DEFAULT_READERS = 1

export function resolveReadPoolWorkers({ env = process.env, parallelism = availableParallelism() } = {}) {
  const raw = env?.VM2API_PG_READ_WORKERS ?? env?.VM2API_DB_READ_WORKERS
  if (raw != null && String(raw).trim() !== '') {
    const n = Number.parseInt(String(raw).trim(), 10)
    if (Number.isFinite(n)) return Math.max(1, Math.min(MAX_READERS, n))
  }
  if (String(env?.KIN_GATEWAY_EMBEDDED || '').trim() === '1') {
    return EMBEDDED_DEFAULT_READERS
  }
  return Math.max(1, Math.min(MAX_READERS, Math.max(1, Number(parallelism) || 1) - 1))
}

let mode = null // 'postgres' | null
let pgPoolRef = null
let readers = []
let ready = null
let rr = 0
let seq = 0
/** @type {Map<number, { resolve: Function, reject: Function, reader: { worker: Worker, opened: Promise<void>, inflight: number } }>} */
const pending = new Map()

export function usagePoolEnabled() {
  return readers.length > 0
}

export function startPgReadPool(pgSyncDb, pgPool) {
  if (!pgSyncDb || typeof pgSyncDb.createChannel !== 'function') return Promise.resolve()
  if (mode === 'postgres' && pgPoolRef === pgPool && ready) return ready
  stopSqlitePool()
  mode = 'postgres'
  pgPoolRef = pgPool || null
  const workerCount = resolveReadPoolWorkers()
  readers = Array.from({ length: workerCount }, () => spawnPgReadWorker(pgSyncDb.createChannel()))
  ready = Promise.all(readers.map((worker) => worker.opened))
  ready.catch((err) => console.warn('[pg-read-pool]', err?.message || err))
  return ready
}

export function stopSqlitePool() {
  const dying = readers
  readers = []
  mode = null
  pgPoolRef = null
  ready = null
  rr = 0
  for (const worker of dying) {
    worker.worker.terminate()
  }
  for (const [id, waiter] of pending) {
    pending.delete(id)
    waiter.reject(new Error('db read pool stopped'))
  }
}

export async function usageRead({ kind, method, args = [], mutedErrorClasses = [] }) {
  const reader = await claim()
  return call(reader, { kind, method, args, mutedErrorClasses })
}

/** Read-only SQL. Runs natively async on pg.Pool when available, or on a pg-read-worker thread. */
export async function readAll(sql, params = []) {
  if (mode === 'postgres' && pgPoolRef) {
    const translated = translateSqliteToPg(sql)
    if (translated.special?.kind === 'noop') return []
    if (translated.special?.kind === 'static') return translated.special.rows
    const res = await pgPoolRef.query(translated.sql, sanitizePgParams(params))
    return res.rows
  }
  const reader = await claim()
  return call(reader, { op: 'all', sql, params })
}

function attachWorkerHandlers(worker, settle) {
  worker.on('message', (msg) => {
    if (msg && msg.ready === true) {
      settle.resolve()
      return
    }
    if (msg && msg.ready === false) {
      settle.reject(new Error(msg.error || 'db reader worker failed'))
      return
    }
    const waiter = pending.get(msg?.id)
    if (!waiter) return
    pending.delete(msg.id)
    if (waiter.reader.inflight > 0) waiter.reader.inflight -= 1
    if (msg.ok) waiter.resolve(msg.result)
    else waiter.reject(new Error(msg.error || 'db reader worker failed'))
  })
  worker.on('error', (err) => {
    settle.reject(err)
    failWorker(worker, err)
  })
  worker.on('exit', (code) => {
    if (code !== 0) failWorker(worker, new Error(`db reader worker exited ${code}`))
  })
}

function spawnPgReadWorker(port) {
  const worker = new Worker(pgReadWorkerUrl, {
    workerData: { port },
    transferList: [port],
  })
  worker.unref()
  let settle
  const opened = new Promise((resolve, reject) => {
    settle = { resolve, reject }
  })
  attachWorkerHandlers(worker, settle)
  return { worker, opened, inflight: 0 }
}

function failWorker(worker, err) {
  for (const [id, waiter] of pending) {
    if (waiter.reader.worker !== worker) continue
    pending.delete(id)
    if (waiter.reader.inflight > 0) waiter.reader.inflight -= 1
    waiter.reject(err instanceof Error ? err : new Error(String(err)))
  }
}

/** Pick reader with lowest inflight count, breaking ties round-robin to prevent HOL blocking. */
export function selectLeastInflightReader(pool, startCursor = 0) {
  const len = pool.length
  if (!len) return { reader: null, nextCursor: 0 }
  const start = ((startCursor % len) + len) % len
  let bestIdx = start
  let bestInflight = pool[start].inflight
  for (let offset = 1; offset < len; offset += 1) {
    const idx = (start + offset) % len
    const cur = pool[idx].inflight
    if (cur < bestInflight) {
      bestInflight = cur
      bestIdx = idx
      if (cur === 0) break
    }
  }
  return { reader: pool[bestIdx], nextCursor: (bestIdx + 1) % len }
}

async function claim() {
  if (!ready) throw new Error('db read pool is not started')
  await ready
  if (!readers.length) throw new Error('db read pool is not started')
  const { reader, nextCursor } = selectLeastInflightReader(readers, rr)
  rr = nextCursor
  return reader
}

function call(reader, body) {
  const id = ++seq
  reader.inflight += 1
  return new Promise((resolve, reject) => {
    pending.set(id, { resolve, reject, reader })
    try {
      reader.worker.postMessage({ id, ...body })
    } catch (err) {
      pending.delete(id)
      if (reader.inflight > 0) reader.inflight -= 1
      reject(err)
    }
  })
}
