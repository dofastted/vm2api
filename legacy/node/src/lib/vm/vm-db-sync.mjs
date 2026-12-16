/**
 * VM metadata DB mirror — write-through + reconcile + fs.watch.
 *
 * Policy (aligned with `vms-repo.mjs`):
 *   - `vms/*.json` stay the runtime metadata single-writer surface; live OAuth
 *     secrets stay strictly in the slot worker `credentials.json`.
 *   - Every vm.json write is mirrored into the `vms` table (non-secret metadata,
 *     identity, expiry, and credential presence flags only):
 *       1. write-through hook installed on vm-file.atomicWriteJson
 *       2. explicit syncVmFile() calls from writers that bypass vm-file
 *       3. startup reconcile: newer file → upsert; missing file + DB row →
 *          rebuild the file from vm_json (disaster/restore pull-up)
 *       4. fs.watch on vms/ (debounced) catches external edits
 *   - active.json ↔ settings.active_vm mirrored the same way.
 *
 * All entry points no-op safely when the global DB is not open, so unit
 * tests that exercise oauth-credentials/vm-registry against bare temp dirs
 * keep working without a database.
 */

import fs from 'node:fs'
import path from 'node:path'
import { isDbOpen, getDb, getPgPool } from '../db/database.mjs'
import { notifyDbTablesMutated } from '../cache/index.mjs'
import { VmsRepo, buildSafeVmRowParams } from '../db/repos/vms-repo.mjs'
import { VmPoolsRepo } from '../db/repos/vm-pools-repo.mjs'
import { deleteCodexRuntimePgAsync } from '../db/repos/codex-runtime-repo.mjs'
import { getActiveCodexRuntimeStore } from '../pool/codex-runtime-store.mjs'
import { setVmWriteHook, atomicWriteJson, isVmRecordFile } from './vm-file.mjs'
import { migrateScheduleFields, reclaimAssignedVms, repairSlotSmbios, repairVmProxyCliEnabled } from './vm-registry.mjs'

const ACTIVE_VM_KEY = 'active_vm'
const WATCH_DEBOUNCE_MS = 500
const PG_UPSERT_BATCH_CHUNK = 100
const PG_DELETE_RETRY_BASE_MS = 1_000
const PG_DELETE_RETRY_MAX_MS = 30_000
const DB_SYNC_WARN_THROTTLE_MS = 30_000
const DB_SYNC_WARN_CACHE_MAX = 1024

let _repo = null
let _watcher = null
let _watchTimer = null
let _projectRoot = null
let _explicitPgPool = null
let _watchFullScan = false
let _lastActiveVmId = null
let _pgPendingActive = undefined
let _pgFlushScheduled = false
let _pgFlushSeq = 0
let _pgScheduledSeq = 0
let _pgFlushChain = Promise.resolve()
let _pgDeleteRetryTimer = null
let _pgDeleteRetryAttempts = 0
let _mirrorFailureCount = 0

const _lastSyncedMtime = new Map() // filePath -> Math.floor(mtimeMs)
const _watchDirtyFiles = new Set() // base filenames changed inside vms/
const _pgPendingVms = new Map() // vmId -> { vm, mtimeMs }
const _pgPendingDeletes = new Set() // vmId currently queued for PG DELETE
const _lastWarnAtByKey = new Map() // `${op}:${id}` -> timestamp ms

export function getVmDbSyncFailureCount() {
  return _mirrorFailureCount
}

function recordVmDbSyncFailure(key, op, err) {
  _mirrorFailureCount += 1
  const id = String(key || 'unknown')
  const throttleKey = `${op}:${id}`
  const now = Date.now()
  const last = _lastWarnAtByKey.get(throttleKey) || 0
  if (now - last >= DB_SYNC_WARN_THROTTLE_MS) {
    _lastWarnAtByKey.set(throttleKey, now)
    if (_lastWarnAtByKey.size > DB_SYNC_WARN_CACHE_MAX) {
      const oldest = _lastWarnAtByKey.keys().next().value
      if (oldest !== undefined) _lastWarnAtByKey.delete(oldest)
    }
    console.warn(`[vm-db-sync] ${op} failed for ${id} (failures=${_mirrorFailureCount}): ${err?.message || err}`)
  }
}

function repo() {
  if (!isDbOpen()) return null
  if (!_repo || _repo.db !== getDb()) _repo = new VmsRepo(getDb())
  return _repo
}

function resolvePgPool() {
  if (_explicitPgPool && typeof _explicitPgPool.query === 'function') return _explicitPgPool
  if (!isDbOpen()) return null
  const db = getDb()
  if (db?.engine === 'postgres') {
    const pool = getPgPool()
    if (pool && typeof pool.query === 'function') return pool
  }
  return null
}

/** Optional test/runtime seam to bind or clear an explicit async pgPool. */
export function setVmDbSyncPgPool(pgPool = null) {
  _explicitPgPool = pgPool || null
  if (!_explicitPgPool) {
    clearPgDeleteRetryTimer()
    _pgDeleteRetryAttempts = 0
  }
}

async function upsertVmsPgAsync(pgPool, entries) {
  if (!entries.length) return 0
  const now = new Date().toISOString()
  let written = 0
  for (let i = 0; i < entries.length; i += PG_UPSERT_BATCH_CHUNK) {
    const chunk = entries.slice(i, i + PG_UPSERT_BATCH_CHUNK)
    const cols = {
      id: [],
      name: [],
      status: [],
      schedulable: [],
      email: [],
      account_uuid: [],
      org_uuid: [],
      oauth_expires_at: [],
      oauth_source: [],
      proxy_id: [],
      claude_code_version: [],
      timezone: [],
      locale: [],
      owner_user_id: [],
      origin: [],
      vm_json: [],
      encrypted: [],
      file_mtime_ms: [],
      synced_at: [],
      created_at: [],
      updated_at: [],
      prompt_mask_override: [],
    }
    for (const item of chunk) {
      const p = buildSafeVmRowParams(item.vm, item.mtimeMs, now)
      for (const k of Object.keys(cols)) cols[k].push(p[k])
    }
    await pgPool.query(
      `INSERT INTO vms (
        id, name, status, schedulable, email, account_uuid, org_uuid,
        oauth_expires_at, oauth_source,
        proxy_id, claude_code_version, timezone, locale,
        owner_user_id, origin,
        vm_json, encrypted, file_mtime_ms, synced_at, created_at, updated_at, prompt_mask_override
      )
      SELECT * FROM UNNEST(
        $1::text[], $2::text[], $3::text[], $4::integer[], $5::text[], $6::text[], $7::text[],
        $8::text[], $9::text[],
        $10::text[], $11::text[], $12::text[], $13::text[],
        $14::text[], $15::text[],
        $16::text[], $17::integer[], $18::bigint[], $19::text[], $20::text[], $21::text[], $22::text[]
      )
      ON CONFLICT (id) DO UPDATE SET
        name = EXCLUDED.name, status = EXCLUDED.status, schedulable = EXCLUDED.schedulable,
        email = EXCLUDED.email, account_uuid = EXCLUDED.account_uuid, org_uuid = EXCLUDED.org_uuid,
        oauth_expires_at = EXCLUDED.oauth_expires_at,
        oauth_source = EXCLUDED.oauth_source, proxy_id = EXCLUDED.proxy_id,
        claude_code_version = EXCLUDED.claude_code_version, timezone = EXCLUDED.timezone,
        locale = EXCLUDED.locale, owner_user_id = EXCLUDED.owner_user_id, origin = EXCLUDED.origin,
        vm_json = EXCLUDED.vm_json, encrypted = EXCLUDED.encrypted,
        file_mtime_ms = EXCLUDED.file_mtime_ms, synced_at = EXCLUDED.synced_at,
        updated_at = EXCLUDED.updated_at, prompt_mask_override = EXCLUDED.prompt_mask_override`,
      [
        cols.id,
        cols.name,
        cols.status,
        cols.schedulable,
        cols.email,
        cols.account_uuid,
        cols.org_uuid,
        cols.oauth_expires_at,
        cols.oauth_source,
        cols.proxy_id,
        cols.claude_code_version,
        cols.timezone,
        cols.locale,
        cols.owner_user_id,
        cols.origin,
        cols.vm_json,
        cols.encrypted,
        cols.file_mtime_ms,
        cols.synced_at,
        cols.created_at,
        cols.updated_at,
        cols.prompt_mask_override,
      ],
    )
    written += chunk.length
  }
  return written
}

/** Scheduler nodes a slot id can name; other node types (Gemini, endpoints) share no ids with slots. */
const SLOT_NODE_TYPES = ['claude_vm', 'codex_vm']

/**
 * A slot's row and every per-slot row the scheduler and runtime keep, in one statement (atomic), so
 * a removed slot leaves nothing that still routes, pins or penalizes it. `accounts` (usage history)
 * and `slot_identities` (marked inactive by the caller) stay. Pools whose membership changed get a
 * new config_version so the scheduler reloads them. Returns the tables that changed.
 */
const DELETE_VM_ROWS_SQL = `WITH
  vms_gone AS (DELETE FROM vms WHERE id = $1 RETURNING 1),
  vm_pool_members_gone AS (DELETE FROM vm_pool_members WHERE vm_id = $1 RETURNING 1),
  account_runtime_gone AS (DELETE FROM account_runtime WHERE vm_id = $1 RETURNING 1),
  sticky_sessions_gone AS (DELETE FROM sticky_sessions WHERE vm_id = $1 RETURNING 1),
  scheduler_node_penalties_gone AS (
    DELETE FROM scheduler_node_penalties WHERE node_type = ANY($2::text[]) AND node_id = $1 RETURNING 1),
  scheduler_sticky_bindings_gone AS (
    DELETE FROM scheduler_sticky_bindings WHERE node_type = ANY($2::text[]) AND node_id = $1 RETURNING 1),
  scheduler_pool_members_gone AS (
    DELETE FROM scheduler_pool_members WHERE node_type = ANY($2::text[]) AND node_id = $1 RETURNING pool_id),
  scheduler_pools_gone AS (
    UPDATE scheduler_pools SET config_version = config_version + 1, updated_at = $3
    WHERE id IN (SELECT pool_id FROM scheduler_pool_members_gone) RETURNING 1)
SELECT ${[
  'vms',
  'vm_pool_members',
  'account_runtime',
  'sticky_sessions',
  'scheduler_node_penalties',
  'scheduler_sticky_bindings',
  'scheduler_pool_members',
  'scheduler_pools',
]
  .map((t) => `(SELECT count(*) FROM ${t}_gone)::int AS ${t}`)
  .join(', ')}`

async function deleteVmRowsPg(pgPool, id) {
  const res = await pgPool.query(DELETE_VM_ROWS_SQL, [id, SLOT_NODE_TYPES, new Date().toISOString()])
  const counts = res?.rows?.[0]
  if (!counts) return ['vms']
  return Object.keys(counts).filter((t) => Number(counts[t]) > 0)
}

/**
 * Remove a slot's rows and wait until PostgreSQL confirms the `vms` row is gone. Call only after
 * the slot files are deleted: a write to vms/<id>.json in between would upsert the row again.
 */
export async function removeVmFromDbConfirmed(id) {
  removeVmFromDb(id)
  await flushVmDbSyncAsync()
  const pgPool = resolvePgPool()
  if (!pgPool) return { ok: true, skipped: 'no_pg' }
  const { rowCount } = await pgPool.query('SELECT 1 FROM vms WHERE id = $1', [String(id)])
  return rowCount ? { ok: false, error: 'vms row still present after delete' } : { ok: true }
}

async function upsertActiveVmPgAsync(pgPool, activeVmId) {
  await pgPool.query(
    `INSERT INTO settings (key, value, updated_at)
    VALUES ($1, $2, $3)
    ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at`,
    [ACTIVE_VM_KEY, JSON.stringify(activeVmId), new Date().toISOString()],
  )
}

function clearPgDeleteRetryTimer() {
  if (_pgDeleteRetryTimer) {
    clearTimeout(_pgDeleteRetryTimer)
    _pgDeleteRetryTimer = null
  }
}

function schedulePgDeleteRetry() {
  if (_pgPendingDeletes.size === 0 || _pgDeleteRetryTimer) return
  const delay = Math.min(PG_DELETE_RETRY_BASE_MS * 2 ** Math.min(_pgDeleteRetryAttempts, 5), PG_DELETE_RETRY_MAX_MS)
  _pgDeleteRetryAttempts += 1
  _pgDeleteRetryTimer = setTimeout(() => {
    _pgDeleteRetryTimer = null
    if (_pgPendingDeletes.size === 0) return
    void flushVmDbSyncAsync().catch((err) => {
      recordVmDbSyncFailure('pg-delete-retry', 'flush', err)
    })
  }, delay)
  if (typeof _pgDeleteRetryTimer.unref === 'function') _pgDeleteRetryTimer.unref()
}

function schedulePgFlush() {
  _pgScheduledSeq = _pgFlushSeq
  if (_pgFlushScheduled) return
  _pgFlushScheduled = true
  queueMicrotask(() => {
    _pgFlushScheduled = false
    if (_pgFlushSeq > _pgScheduledSeq) return
    void flushVmDbSyncAsync().catch((err) => {
      recordVmDbSyncFailure('pg-flush', 'flush', err)
    })
  })
}

/** Drain all pending async PostgreSQL VM mirror upserts and deletes (no-op in SQLite mode). */
export function flushVmDbSyncAsync() {
  _pgFlushSeq += 1
  const run = async () => {
    const pgPool = resolvePgPool()
    if (!pgPool) {
      _pgPendingVms.clear()
      _pgPendingDeletes.clear()
      _pgPendingActive = undefined
      clearPgDeleteRetryTimer()
      _pgDeleteRetryAttempts = 0
      return { upserted: 0, deleted: 0, activeUpdated: false }
    }
    let upserted = 0
    let deleted = 0
    let activeUpdated = false
    for (let round = 0; round < 8; round += 1) {
      if (_pgPendingVms.size === 0 && _pgPendingDeletes.size === 0 && _pgPendingActive === undefined) break
      const vmEntries = [..._pgPendingVms.entries()]
      _pgPendingVms.clear()
      const deleteIds = [..._pgPendingDeletes]
      _pgPendingDeletes.clear()
      const pendingActive = _pgPendingActive
      _pgPendingActive = undefined
      const mutated = []
      try {
        if (vmEntries.length > 0) {
          upserted += await upsertVmsPgAsync(
            pgPool,
            vmEntries.map(([, item]) => item),
          )
          mutated.push('vms')
        }
        if (pendingActive !== undefined) {
          await upsertActiveVmPgAsync(pgPool, pendingActive)
          _lastActiveVmId = pendingActive
          activeUpdated = true
          mutated.push('settings')
        }
      } catch (err) {
        for (const id of deleteIds) {
          if (!_pgPendingVms.has(id)) _pgPendingDeletes.add(id)
        }
        for (const [id, item] of vmEntries) {
          if (!_pgPendingVms.has(id) && !_pgPendingDeletes.has(id)) _pgPendingVms.set(id, item)
        }
        if (pendingActive !== undefined && _pgPendingActive === undefined) {
          _pgPendingActive = pendingActive
        }
        if (_pgPendingDeletes.size > 0) schedulePgDeleteRetry()
        throw err
      }
      let deleteFailed = false
      for (const id of deleteIds) {
        try {
          for (const table of await deleteVmRowsPg(pgPool, id)) if (!mutated.includes(table)) mutated.push(table)
          deleted += 1
        } catch (err) {
          recordVmDbSyncFailure(id, 'pg-delete', err)
          if (!_pgPendingVms.has(id)) _pgPendingDeletes.add(id)
          deleteFailed = true
        }
      }
      if (mutated.length > 0) {
        notifyDbTablesMutated(mutated)
      }
      if (deleteFailed) {
        if (_pgPendingDeletes.size > 0) schedulePgDeleteRetry()
        break
      }
      if (_pgPendingDeletes.size === 0) {
        clearPgDeleteRetryTimer()
        _pgDeleteRetryAttempts = 0
      }
    }
    return { upserted, deleted, activeUpdated }
  }
  const next = _pgFlushChain.then(run, run)
  _pgFlushChain = next.catch(() => {})
  return next
}

function isVmJsonPath(filePath) {
  const base = path.basename(String(filePath || ''))
  const dir = path.basename(path.dirname(String(filePath || '')))
  if (dir !== 'vms') return false
  return isVmRecordFile(base) || base === 'active.json'
}

/** Mirror one vms/*.json file into the DB (safe no-op without DB; async pgPool in PG mode). */
export function syncVmFile(filePath, parsedOrData = undefined) {
  const pgPool = resolvePgPool()
  const r = pgPool ? null : repo()
  if (!pgPool && !r) return false
  try {
    const base = path.basename(filePath)
    const st = fs.statSync(filePath)
    const mtimeFloor = Math.floor(st.mtimeMs)
    const resolvePayload = () => {
      if (parsedOrData && typeof parsedOrData === 'object') return parsedOrData
      if (typeof parsedOrData === 'string') return JSON.parse(parsedOrData)
      return JSON.parse(fs.readFileSync(filePath, 'utf8'))
    }
    if (base === 'active.json') {
      const a = resolvePayload()
      _lastSyncedMtime.set(filePath, mtimeFloor)
      if (!a?.active_vm) return true
      if (pgPool) {
        if (a.active_vm !== _lastActiveVmId) {
          _pgPendingActive = a.active_vm
          schedulePgFlush()
        }
      } else {
        r.setActiveVmId(a.active_vm)
        _lastActiveVmId = a.active_vm
      }
      return true
    }
    const vm = resolvePayload()
    if (!vm?.id) return false
    _lastSyncedMtime.set(filePath, mtimeFloor)
    if (pgPool) {
      const key = String(vm.id)
      const snapshot = parsedOrData && typeof parsedOrData === 'object' ? structuredClone(vm) : vm
      _pgPendingDeletes.delete(key)
      _pgPendingVms.set(key, { vm: snapshot, mtimeMs: st.mtimeMs })
      schedulePgFlush()
    } else {
      r.upsertFromVmJson(vm, { mtimeMs: st.mtimeMs })
    }
    return true
  } catch (err) {
    recordVmDbSyncFailure(path.basename(String(filePath || '')), 'sync', err)
    return false
  }
}

/** Remove a VM row (called when the vm.json file is deleted). */
export function removeVmFromDb(id) {
  if (!id) return false
  const key = String(id)
  _pgPendingVms.delete(key)
  if (_projectRoot) {
    _lastSyncedMtime.delete(path.join(_projectRoot, 'vms', `${key}.json`))
  }
  const pgPool = resolvePgPool()
  const r = pgPool ? null : repo()
  if (!pgPool && !r) return false
  let removed = false
  if (pgPool) {
    _pgPendingDeletes.add(key)
    schedulePgFlush()
    removed = true
  } else {
    removed = r.remove(id)
  }
  // A deleted slot must not linger in named pools or codex_slot_runtime: the panel
  // cannot render or uncheck an unknown id, and every save of that pool used to fail.
  const store = getActiveCodexRuntimeStore()
  if (store) {
    void store.delete(id).catch(() => {})
  } else if (isDbOpen()) {
    if (pgPool) {
      void deleteCodexRuntimePgAsync(pgPool, id).catch(() => {})
    } else {
      try {
        getDb().prepare('DELETE FROM codex_slot_runtime WHERE vm_id = ?').run(key)
      } catch {}
    }
  }
  if (isDbOpen()) {
    try {
      new VmPoolsRepo(getDb()).removeVm(id)
    } catch {}
  }
  return removed
}

function pruneVmPools(knownIds) {
  if (!isDbOpen()) return []
  try {
    return new VmPoolsRepo(getDb()).pruneUnknown(knownIds)
  } catch {
    return []
  }
}

/** Forget settings.active_vm so startup reconcile does not rewrite active.json. */
export function clearActiveVmFromDb() {
  _lastActiveVmId = null
  _pgPendingActive = undefined
  const pgPool = resolvePgPool()
  if (pgPool) {
    const del = _pgFlushChain.then(async () => {
      try {
        await pgPool.query('DELETE FROM settings WHERE key = $1', [ACTIVE_VM_KEY])
        notifyDbTablesMutated(['settings'])
      } catch (err) {
        recordVmDbSyncFailure('active.json', 'pg-clear-active', err)
      }
    })
    _pgFlushChain = del.catch(() => {})
    return true
  }
  const r = repo()
  if (!r) return false
  r.clearActiveVmId()
  return true
}

/**
 * Startup reconcile:
 *   - file newer than DB row (or row missing) → upsert from file
 *   - DB row exists but file missing → rebuild file from vm_json
 * @returns {{ upserted: number, rebuilt: number, active: string|null }}
 */
export function reconcileVms(projectRoot) {
  const r = repo()
  if (!r) return { upserted: 0, rebuilt: 0, active: null }
  const dir = path.join(projectRoot, 'vms')
  const out = { upserted: 0, rebuilt: 0, active: null }
  const seen = new Set()

  // Fetch existing mtimes in one query instead of N per-file r.get() round trips.
  const dbMtimes = new Map()
  for (const row of r.db.prepare('SELECT id, file_mtime_ms FROM vms').all()) {
    if (row?.id) dbMtimes.set(String(row.id), Number(row.file_mtime_ms) || 0)
  }

  if (fs.existsSync(dir)) {
    for (const f of fs.readdirSync(dir)) {
      if (!isVmRecordFile(f)) continue
      const file = path.join(dir, f)
      try {
        const vm = JSON.parse(fs.readFileSync(file, 'utf8'))
        if (!vm?.id) continue
        const id = String(vm.id)
        seen.add(id)
        const st = fs.statSync(file)
        const mtimeFloor = Math.floor(st.mtimeMs)
        _lastSyncedMtime.set(file, mtimeFloor)
        const prevMtime = dbMtimes.has(id) ? dbMtimes.get(id) : null
        if (prevMtime === null || prevMtime < mtimeFloor) {
          r.upsertFromVmJson(vm, { mtimeMs: st.mtimeMs })
          out.upserted += 1
        }
      } catch (err) {
        recordVmDbSyncFailure(f, 'reconcile-file', err)
      }
    }
  }

  // Single r.list() pass: rebuild missing files and collect known ids for pool pruning.
  const rows = r.list()
  const known = new Set(seen)
  for (const row of rows) {
    if (!row?.id || !row.vm) continue
    known.add(row.id)
    if (seen.has(row.id)) continue
    try {
      fs.mkdirSync(dir, { recursive: true })
      const file = path.join(dir, `${row.id}.json`)
      atomicWriteJson(file, row.vm, { mode: 0o600 })
      out.rebuilt += 1
    } catch (err) {
      recordVmDbSyncFailure(row.id, 'reconcile-rebuild', err)
    }
  }

  // Pool memberships for slots that exist nowhere any more (file deleted outside
  // the panel, or DB row gone). Rebuilt rows above count as alive.
  out.pruned_pool_members = pruneVmPools(known)

  // active.json ↔ settings.active_vm
  const activeFile = path.join(dir, 'active.json')
  try {
    if (fs.existsSync(activeFile)) {
      const st = fs.statSync(activeFile)
      _lastSyncedMtime.set(activeFile, Math.floor(st.mtimeMs))
      const a = JSON.parse(fs.readFileSync(activeFile, 'utf8'))
      if (a?.active_vm) {
        r.setActiveVmId(a.active_vm)
        _lastActiveVmId = a.active_vm
        out.active = a.active_vm
      }
    } else {
      const dbActive = r.getActiveVmId()
      if (dbActive) {
        fs.mkdirSync(dir, { recursive: true })
        atomicWriteJson(activeFile, { active_vm: dbActive, updated_at: new Date().toISOString() })
        _lastActiveVmId = dbActive
        out.active = dbActive
      }
    }
  } catch (err) {
    recordVmDbSyncFailure('active.json', 'reconcile-active', err)
  }

  return out
}

/**
 * Install the write-through hook + directory watcher.
 * Call once at server startup, after openDatabase().
 */
export function initVmDbSync(projectRoot, { watch = true } = {}) {
  _projectRoot = projectRoot
  setVmWriteHook((filePath, parsedOrData) => {
    if (isVmJsonPath(filePath)) syncVmFile(filePath, parsedOrData)
  })
  const result = reconcileVms(projectRoot)
  // Older releases soft-deleted tenants without releasing their assigned slots.
  // Only confirmed deletions qualify; disabled/missing users and private slots stay isolated.
  const deletedOwners = isDbOpen()
    ? new Set(
        getDb()
          .prepare('SELECT id FROM users WHERE deleted_at IS NOT NULL')
          .all()
          .map((row) => row.id),
      )
    : new Set()
  result.reclaimed_vm_ids = reclaimAssignedVms(projectRoot, deletedOwners, {
    onError: (error, name) => {
      console.warn(`[vm] ownership recovery skipped ${name}: ${error.code || error.name}`)
    },
  })
  try {
    result.proxy_cli_repaired = repairVmProxyCliEnabled(projectRoot).length
  } catch {
    result.proxy_cli_repaired = 0
  }
  try {
    result.smbios_repaired = repairSlotSmbios(projectRoot).length
  } catch {
    result.smbios_repaired = 0
  }
  try {
    const migrated = migrateScheduleFields(projectRoot)
    result.schedule_migrated = migrated.length
    for (const row of migrated) {
      console.warn(
        `[vm] schedule state ${row.id}: ${row.from || '-'} -> ${row.state}${row.reason ? `:${row.reason}` : ''}`,
      )
    }
  } catch (error) {
    console.warn(`[vm] schedule state migration failed: ${error?.message || error}`)
    result.schedule_migrated = 0
  }
  if (watch) startVmWatch(projectRoot)
  return result
}

/**
 * Record the current mtime of every record the watcher has no baseline for. The watcher then syncs only edits made
 * after it started: macOS FSEvents can deliver creation events from just before `fs.watch` began, which would
 * otherwise read an untouched file as an external edit (Linux inotify does not replay). A record already synced
 * keeps its own baseline.
 */
function seedWatchBaseline(dir) {
  let names = []
  try {
    names = fs.readdirSync(dir)
  } catch {
    return
  }
  for (const base of names) {
    if (!isVmRecordFile(base) && base !== 'active.json') continue
    const file = path.join(dir, base)
    if (_lastSyncedMtime.has(file)) continue
    try {
      _lastSyncedMtime.set(file, Math.floor(fs.statSync(file).mtimeMs))
    } catch {}
  }
}

/** Debounced fs.watch on vms/ — catches external edits/manual fixes incrementally. */
export function startVmWatch(projectRoot) {
  stopVmWatch()
  const dir = path.join(projectRoot, 'vms')
  if (!fs.existsSync(dir)) return false
  seedWatchBaseline(dir)
  try {
    _watcher = fs.watch(dir, (_eventType, filename) => {
      if (typeof filename === 'string' && filename) {
        const base = path.basename(filename)
        if (isVmRecordFile(base) || base === 'active.json') {
          _watchDirtyFiles.add(base)
        } else {
          // Ignore temp files (.tmp) and unrelated files to prevent 200-VM watch storms
          return
        }
      } else {
        _watchFullScan = true
      }
      if (_watchTimer) clearTimeout(_watchTimer)
      _watchTimer = setTimeout(() => {
        _watchTimer = null
        try {
          reconcileDeletionsAndChanges(projectRoot)
        } catch {}
      }, WATCH_DEBOUNCE_MS)
      if (typeof _watchTimer.unref === 'function') _watchTimer.unref()
    })
    return true
  } catch {
    // non-fatal: write-through hook still covers the primary path
    _watcher = null
    return false
  }
}

function syncChangedVmFilesPgAsync(pgPool, dir, candidates) {
  if (!candidates.length) return
  void (async () => {
    try {
      const ids = candidates.map((c) => String(c.vm.id))
      const res = await pgPool.query('SELECT id, file_mtime_ms FROM vms WHERE id = ANY($1::text[])', [ids])
      const existingMtime = new Map()
      for (const row of res?.rows || []) {
        if (row?.id) existingMtime.set(String(row.id), Number(row.file_mtime_ms) || 0)
      }
      let queued = false
      for (const c of candidates) {
        const prevMtime = existingMtime.get(String(c.vm.id)) ?? -1
        if (prevMtime < c.mtimeFloor) {
          _pgPendingVms.set(String(c.vm.id), { vm: c.vm, mtimeMs: c.mtimeMs })
          queued = true
        }
        _lastSyncedMtime.set(c.file, c.mtimeFloor)
      }
      if (queued) await flushVmDbSyncAsync()
    } catch (err) {
      recordVmDbSyncFailure('watch-pg-sync', 'watch-sync', err)
    }
  })()
}

function reconcileDeletionsAndChanges(projectRoot) {
  const pgPool = resolvePgPool()
  const r = pgPool ? null : repo()
  if (!pgPool && !r) return
  const dirtyFiles = [..._watchDirtyFiles]
  const fullScan = _watchFullScan
  _watchDirtyFiles.clear()
  _watchFullScan = false
  reconcileVmsChangesOnly(projectRoot, { r, pgPool, dirtyFiles, fullScan })
}

/**
 * Watch-triggered pass: upsert only changed files; DO NOT rebuild deleted files
 * (a panel-initiated VM delete must stay deleted — server removes the row).
 * In PG mode, never loops synchronous `r.get(vm.id)` across all VMs.
 */
function reconcileVmsChangesOnly(projectRoot, { r, pgPool, dirtyFiles = [], fullScan = false }) {
  const dir = path.join(projectRoot, 'vms')
  if (!fs.existsSync(dir)) return
  const targets = fullScan ? fs.readdirSync(dir) : dirtyFiles
  const pgCandidates = []

  for (const base of targets) {
    if (base === 'active.json') {
      const activeFile = path.join(dir, 'active.json')
      try {
        if (!fs.existsSync(activeFile)) continue
        const st = fs.statSync(activeFile)
        const mtimeFloor = Math.floor(st.mtimeMs)
        if (mtimeFloor <= (_lastSyncedMtime.get(activeFile) || 0)) continue
        _lastSyncedMtime.set(activeFile, mtimeFloor)
        const a = JSON.parse(fs.readFileSync(activeFile, 'utf8'))
        if (a?.active_vm && a.active_vm !== _lastActiveVmId) {
          if (pgPool) {
            _pgPendingActive = a.active_vm
            schedulePgFlush()
          } else if (a.active_vm !== r.getActiveVmId()) {
            r.setActiveVmId(a.active_vm)
            _lastActiveVmId = a.active_vm
          }
        }
      } catch {}
      continue
    }
    if (!isVmRecordFile(base)) continue
    const file = path.join(dir, base)
    try {
      const st = fs.statSync(file)
      const mtimeFloor = Math.floor(st.mtimeMs)
      if (mtimeFloor <= (_lastSyncedMtime.get(file) || 0)) continue
      const vm = JSON.parse(fs.readFileSync(file, 'utf8'))
      if (!vm?.id) continue
      if (pgPool) {
        pgCandidates.push({ file, vm, mtimeMs: st.mtimeMs, mtimeFloor })
      } else {
        _lastSyncedMtime.set(file, mtimeFloor)
        const row = r.get(vm.id)
        if (!row || (row.file_mtime_ms || 0) < mtimeFloor) {
          r.upsertFromVmJson(vm, { mtimeMs: st.mtimeMs })
        }
      }
    } catch {
      _lastSyncedMtime.delete(file)
    }
  }

  if (pgPool && pgCandidates.length > 0) {
    syncChangedVmFilesPgAsync(pgPool, dir, pgCandidates)
  }
}

export function stopVmWatch() {
  if (_watchTimer) {
    clearTimeout(_watchTimer)
    _watchTimer = null
  }
  clearPgDeleteRetryTimer()
  _pgDeleteRetryAttempts = 0
  _watchDirtyFiles.clear()
  _watchFullScan = false
  if (_watcher) {
    try {
      _watcher.close()
    } catch {}
    _watcher = null
  }
}

/** Test helper: inspect/clear in-process mtime cache. */
export function resetVmDbSyncState() {
  clearPgDeleteRetryTimer()
  _pgDeleteRetryAttempts = 0
  _lastSyncedMtime.clear()
  _watchDirtyFiles.clear()
  _watchFullScan = false
  _lastActiveVmId = null
  _pgPendingVms.clear()
  _pgPendingDeletes.clear()
  _pgPendingActive = undefined
  _pgFlushScheduled = false
  _pgFlushSeq = 0
  _pgScheduledSeq = 0
  _mirrorFailureCount = 0
  _lastWarnAtByKey.clear()
}
