/**
 * Rename a stopped local slot. The id is the directory and record name;
 * display `name` is a separate label and is not rewritten here.
 */
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { isDbOpen, getDb, withTransaction } from '../db/database.mjs'
import { notifyPrimaryTablesMutated, resolveRepoPgPool, withPgTransaction } from '../db/pg/repo-helper.mjs'
import { VmsRepo, buildSafeVmRowParams } from '../db/repos/vms-repo.mjs'
import {
  findVmContainerNameCollision,
  invalidateReadCache,
  invalidateVmSlotReadCache,
  isValidVmId,
} from './vm-file.mjs'
import { flushVmDbSyncAsync } from './vm-db-sync.mjs'
import { getActiveCodexRuntimeStore } from '../pool/codex-runtime-store.mjs'

const ID_MAX = 64

const PG_VMS_UPSERT_SQL = `
  INSERT INTO vms (
    id, name, status, schedulable, email, account_uuid, org_uuid,
    oauth_expires_at, oauth_source,
    proxy_id, claude_code_version, timezone, locale,
    owner_user_id, origin,
    vm_json, encrypted, file_mtime_ms, synced_at, created_at, updated_at
  ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21)
  ON CONFLICT (id) DO UPDATE SET
    name = EXCLUDED.name, status = EXCLUDED.status, schedulable = EXCLUDED.schedulable,
    email = EXCLUDED.email, account_uuid = EXCLUDED.account_uuid, org_uuid = EXCLUDED.org_uuid,
    oauth_expires_at = EXCLUDED.oauth_expires_at,
    oauth_source = EXCLUDED.oauth_source, proxy_id = EXCLUDED.proxy_id,
    claude_code_version = EXCLUDED.claude_code_version, timezone = EXCLUDED.timezone,
    locale = EXCLUDED.locale, owner_user_id = EXCLUDED.owner_user_id, origin = EXCLUDED.origin,
    vm_json = EXCLUDED.vm_json, encrypted = EXCLUDED.encrypted,
    file_mtime_ms = EXCLUDED.file_mtime_ms, synced_at = EXCLUDED.synced_at,
    updated_at = EXCLUDED.updated_at
`

function vmRowParamArray(p) {
  return [
    p.id,
    p.name,
    p.status,
    p.schedulable,
    p.email,
    p.account_uuid,
    p.org_uuid,
    p.oauth_expires_at,
    p.oauth_source,
    p.proxy_id,
    p.claude_code_version,
    p.timezone,
    p.locale,
    p.owner_user_id,
    p.origin,
    p.vm_json,
    p.encrypted,
    p.file_mtime_ms,
    p.synced_at,
    p.created_at,
    p.updated_at,
  ]
}

function writeJsonNoHook(filePath, obj, { mode } = {}) {
  const data = typeof obj === 'string' ? obj : JSON.stringify(obj, null, 2)
  const dir = path.dirname(filePath)
  const tmp = path.join(dir, `.${path.basename(filePath)}.${process.pid}.${crypto.randomBytes(4).toString('hex')}.tmp`)
  const opts = mode ? { mode } : undefined
  fs.writeFileSync(tmp, data, opts)
  try {
    fs.renameSync(tmp, filePath)
  } catch (err) {
    try {
      fs.rmSync(tmp, { force: true })
    } catch {}
    throw err
  }
  if (mode) {
    try {
      fs.chmodSync(filePath, mode)
    } catch {}
  }
  invalidateReadCache(filePath)
}

export function parseVmRenameId(value) {
  const id = String(value ?? '').trim()
  if (!id || id.length > ID_MAX || !isValidVmId(id)) {
    return { ok: false, error: '编号只能用字母、数字、下划线和连字符，且不能用保留名' }
  }
  return { ok: true, value: id }
}

/** File-level refusal. A live container is checked separately. */
export function vmRenameBlock(vm, { trustLiveContainerCheck = false } = {}) {
  if (!vm) return { status: 404, code: 'vm_not_found', message: 'vm not found' }
  if (vm.node_id) {
    return { status: 409, code: 'remote_vm', message: '远程节点上的槽不能改编号' }
  }
  const status = String(vm.status || '').toLowerCase()
  const allowStaleStoppedRuntime = status === 'stopped' && trustLiveContainerCheck
  const running = status === 'running' || (!allowStaleStoppedRuntime && vm.runtime?.stopped === false)
  if (running) {
    return { status: 409, code: 'vm_running', message: '运行中的槽不能改编号，请先关机' }
  }
  if (Number(vm.inflight) > 0) {
    return { status: 409, code: 'vm_busy', message: '还有在飞请求，不能改编号' }
  }
  return null
}

function tableNames(db) {
  return new Set(
    db
      .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
      .all()
      .map((row) => row.name),
  )
}

function columnNames(db, table) {
  return new Set(
    db
      .prepare(`PRAGMA table_info(${table})`)
      .all()
      .map((row) => row.name),
  )
}

const VM_SCHEDULER_NODE_TYPES = ['claude_vm', 'codex_vm']

/** Point live references at the new id. Request history stays on the old id. */
export function retargetVmId(
  fromId,
  toId,
  { db: explicitDb = null, mirrorVm = null, mtimeMs = null, activeUpdated = false } = {},
) {
  const db = explicitDb || (isDbOpen() ? getDb() : null)
  if (!db) return
  const tables = tableNames(db)
  const now = new Date().toISOString()
  withTransaction(db, () => {
    const move = (table) => {
      if (!tables.has(table) || !columnNames(db, table).has('vm_id')) return
      db.prepare(`UPDATE ${table} SET vm_id = ? WHERE vm_id = ?`).run(toId, fromId)
    }
    move('accounts')
    move('account_runtime')
    move('sticky_sessions')
    move('vm_daily_session_creations')
    move('vm_daily_session_reservations')
    if (tables.has('codex_slot_runtime') && columnNames(db, 'codex_slot_runtime').has('vm_id')) {
      db.prepare('DELETE FROM codex_slot_runtime WHERE vm_id = ?').run(toId)
      db.prepare('UPDATE codex_slot_runtime SET vm_id = ? WHERE vm_id = ?').run(toId, fromId)
    }
    if (tables.has('proxies') && columnNames(db, 'proxies').has('bound_vm_id')) {
      db.prepare('UPDATE proxies SET bound_vm_id = ? WHERE bound_vm_id = ?').run(toId, fromId)
    }
    if (tables.has('crag_shop_orders') && columnNames(db, 'crag_shop_orders').has('activation_vm_id')) {
      db.prepare('UPDATE crag_shop_orders SET activation_vm_id = ? WHERE activation_vm_id = ?').run(toId, fromId)
    }
    if (tables.has('vm_pool_members')) {
      // `vm_pool_members` enforces a global UNIQUE index on `vm_id` (`idx_vm_pool_members_vm`).
      // Purge any stale orphan target rows across all legacy pools before migrating `fromId`.
      db.prepare('DELETE FROM vm_pool_members WHERE vm_id = ?').run(toId)
      db.prepare('UPDATE vm_pool_members SET vm_id = ? WHERE vm_id = ?').run(toId, fromId)
    }
    if (tables.has('scheduler_pool_members')) {
      const poolRows = db
        .prepare(
          "SELECT DISTINCT pool_id FROM scheduler_pool_members WHERE node_type IN ('claude_vm', 'codex_vm') AND node_id IN (?, ?)",
        )
        .all(fromId, toId)
      if (poolRows.length > 0) {
        db.prepare(
          "DELETE FROM scheduler_pool_members WHERE node_type IN ('claude_vm', 'codex_vm') AND node_id = ?",
        ).run(toId)
        db.prepare(
          "UPDATE scheduler_pool_members SET node_id = ?, updated_at = ? WHERE node_type IN ('claude_vm', 'codex_vm') AND node_id = ?",
        ).run(toId, now, fromId)
        if (tables.has('scheduler_pools')) {
          const bumpPool = db.prepare(
            'UPDATE scheduler_pools SET config_version = config_version + 1, updated_at = ? WHERE id = ?',
          )
          for (const row of poolRows) {
            bumpPool.run(now, row.pool_id)
          }
        }
      }
    }
    if (tables.has('scheduler_sticky_bindings')) {
      db.prepare(
        "UPDATE scheduler_sticky_bindings SET node_id = ? WHERE node_type IN ('claude_vm', 'codex_vm') AND node_id = ?",
      ).run(toId, fromId)
    }
    if (tables.has('scheduler_node_penalties')) {
      db.prepare(
        "DELETE FROM scheduler_node_penalties WHERE node_type IN ('claude_vm', 'codex_vm') AND node_id = ?",
      ).run(toId)
      db.prepare(
        "UPDATE scheduler_node_penalties SET node_id = ?, updated_at = ? WHERE node_type IN ('claude_vm', 'codex_vm') AND node_id = ?",
      ).run(toId, now, fromId)
    }
    if (tables.has('api_keys') && columnNames(db, 'api_keys').has('allowed_vms')) {
      const rows = db.prepare('SELECT id, allowed_vms FROM api_keys').all()
      const update = db.prepare('UPDATE api_keys SET allowed_vms = ? WHERE id = ?')
      for (const row of rows) {
        let list
        try {
          list = JSON.parse(row.allowed_vms || '[]')
        } catch {
          continue
        }
        if (!Array.isArray(list) || !list.includes(fromId)) continue
        const next = [...new Set(list.map((item) => (item === fromId ? toId : item)))]
        update.run(JSON.stringify(next), row.id)
      }
    }
    if (tables.has('settings') && columnNames(db, 'settings').has('value')) {
      if (activeUpdated) {
        db.prepare(
          `INSERT INTO settings (key, value, updated_at)
           VALUES ('active_vm', ?, ?)
           ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at`,
        ).run(JSON.stringify(toId), now)
      } else {
        db.prepare("UPDATE settings SET value = ?, updated_at = ? WHERE key = 'active_vm' AND value = ?").run(
          JSON.stringify(toId),
          now,
          JSON.stringify(fromId),
        )
      }
    }
    if (mirrorVm && tables.has('vms')) {
      const vmsRepo = new VmsRepo(db)
      vmsRepo.upsertFromVmJson(mirrorVm, { mtimeMs })
      vmsRepo.remove(fromId)
    }
  })
  getActiveCodexRuntimeStore()?.retargetVmId?.(fromId, toId)
}

const RETARGET_TABLES = [
  'accounts',
  'account_runtime',
  'codex_slot_runtime',
  'sticky_sessions',
  'vm_daily_session_creations',
  'vm_daily_session_reservations',
  'proxies',
  'crag_shop_orders',
  'vm_pool_members',
  'scheduler_pool_members',
  'scheduler_pools',
  'scheduler_sticky_bindings',
  'scheduler_node_penalties',
  'api_keys',
  'settings',
  'vms',
]

/** Native async PG variant of `retargetVmId` using `information_schema.columns` (0 PgSyncDb / sqlite_master). */
export async function retargetVmIdAsync(
  fromId,
  toId,
  { db = null, pgPool = null, mirrorVm = null, mtimeMs = null, activeUpdated = false } = {},
) {
  const conn = db || (isDbOpen() ? getDb() : null)
  const pool = resolveRepoPgPool(conn, pgPool)
  if (!pool) {
    retargetVmId(fromId, toId, { db: conn, mirrorVm, mtimeMs, activeUpdated })
    return
  }
  const { rows: colRows } = await pool.query(
    `SELECT table_name, column_name
     FROM information_schema.columns
     WHERE table_schema = current_schema()
       AND table_name = ANY($1::text[])`,
    [RETARGET_TABLES],
  )
  const colsByTable = new Map()
  for (const row of colRows) {
    let set = colsByTable.get(row.table_name)
    if (!set) {
      set = new Set()
      colsByTable.set(row.table_name, set)
    }
    set.add(row.column_name)
  }
  const mutated = new Set()
  const now = new Date().toISOString()
  await withPgTransaction(pool, async (client) => {
    const move = async (table) => {
      if (!colsByTable.get(table)?.has('vm_id')) return
      const res = await client.query(`UPDATE ${table} SET vm_id = $1 WHERE vm_id = $2`, [toId, fromId])
      if ((res.rowCount || 0) > 0) mutated.add(table)
    }
    await move('accounts')
    await move('account_runtime')
    await move('sticky_sessions')
    await move('vm_daily_session_creations')
    await move('vm_daily_session_reservations')
    if (colsByTable.get('codex_slot_runtime')?.has('vm_id')) {
      const delRes = await client.query('DELETE FROM codex_slot_runtime WHERE vm_id = $1', [toId])
      const updRes = await client.query('UPDATE codex_slot_runtime SET vm_id = $1 WHERE vm_id = $2', [toId, fromId])
      if ((delRes.rowCount || 0) > 0 || (updRes.rowCount || 0) > 0) mutated.add('codex_slot_runtime')
    }
    if (colsByTable.get('proxies')?.has('bound_vm_id')) {
      const res = await client.query('UPDATE proxies SET bound_vm_id = $1 WHERE bound_vm_id = $2', [toId, fromId])
      if ((res.rowCount || 0) > 0) mutated.add('proxies')
    }
    if (colsByTable.get('crag_shop_orders')?.has('activation_vm_id')) {
      const res = await client.query('UPDATE crag_shop_orders SET activation_vm_id = $1 WHERE activation_vm_id = $2', [
        toId,
        fromId,
      ])
      if ((res.rowCount || 0) > 0) mutated.add('crag_shop_orders')
    }
    if (colsByTable.has('vm_pool_members')) {
      // `vm_pool_members` has a global UNIQUE index on `vm_id` (`idx_vm_pool_members_vm`);
      // purge any stale orphan target rows across all pools before migrating `fromId`.
      const delRes = await client.query('DELETE FROM vm_pool_members WHERE vm_id = $1', [toId])
      const updRes = await client.query('UPDATE vm_pool_members SET vm_id = $1 WHERE vm_id = $2', [toId, fromId])
      if ((delRes.rowCount || 0) > 0 || (updRes.rowCount || 0) > 0) mutated.add('vm_pool_members')
    }
    if (colsByTable.get('scheduler_pool_members')?.has('node_id')) {
      const { rows: poolRows } = await client.query(
        `SELECT DISTINCT pool_id
         FROM scheduler_pool_members
         WHERE node_type = ANY($1::text[]) AND node_id = ANY($2::text[])`,
        [VM_SCHEDULER_NODE_TYPES, [fromId, toId]],
      )
      if (poolRows.length > 0) {
        const affectedPoolIds = poolRows.map((r) => r.pool_id)
        const delRes = await client.query(
          `DELETE FROM scheduler_pool_members
           WHERE node_type = ANY($1::text[]) AND node_id = $2`,
          [VM_SCHEDULER_NODE_TYPES, toId],
        )
        const updRes = await client.query(
          `UPDATE scheduler_pool_members
           SET node_id = $1, updated_at = $2
           WHERE node_type = ANY($3::text[]) AND node_id = $4`,
          [toId, now, VM_SCHEDULER_NODE_TYPES, fromId],
        )
        if ((delRes.rowCount || 0) > 0 || (updRes.rowCount || 0) > 0) mutated.add('scheduler_pool_members')
        if (colsByTable.get('scheduler_pools')?.has('config_version')) {
          const poolRes = await client.query(
            `UPDATE scheduler_pools
             SET config_version = config_version + 1, updated_at = $1
             WHERE id = ANY($2::text[])`,
            [now, affectedPoolIds],
          )
          if ((poolRes.rowCount || 0) > 0) mutated.add('scheduler_pools')
        }
      }
    }
    if (colsByTable.get('scheduler_sticky_bindings')?.has('node_id')) {
      const res = await client.query(
        `UPDATE scheduler_sticky_bindings
         SET node_id = $1
         WHERE node_type = ANY($2::text[]) AND node_id = $3`,
        [toId, VM_SCHEDULER_NODE_TYPES, fromId],
      )
      if ((res.rowCount || 0) > 0) mutated.add('scheduler_sticky_bindings')
    }
    if (colsByTable.get('scheduler_node_penalties')?.has('node_id')) {
      const delRes = await client.query(
        `DELETE FROM scheduler_node_penalties
         WHERE node_type = ANY($1::text[]) AND node_id = $2`,
        [VM_SCHEDULER_NODE_TYPES, toId],
      )
      const updRes = await client.query(
        `UPDATE scheduler_node_penalties
         SET node_id = $1, updated_at = $2
         WHERE node_type = ANY($3::text[]) AND node_id = $4`,
        [toId, now, VM_SCHEDULER_NODE_TYPES, fromId],
      )
      if ((delRes.rowCount || 0) > 0 || (updRes.rowCount || 0) > 0) mutated.add('scheduler_node_penalties')
    }
    if (colsByTable.get('api_keys')?.has('allowed_vms')) {
      const { rows } = await client.query('SELECT id, allowed_vms FROM api_keys')
      let apiKeysTouched = false
      for (const row of rows) {
        let list
        try {
          list = JSON.parse(row.allowed_vms || '[]')
        } catch {
          continue
        }
        if (!Array.isArray(list) || !list.includes(fromId)) continue
        const next = [...new Set(list.map((item) => (item === fromId ? toId : item)))]
        await client.query('UPDATE api_keys SET allowed_vms = $1 WHERE id = $2', [JSON.stringify(next), row.id])
        apiKeysTouched = true
      }
      if (apiKeysTouched) mutated.add('api_keys')
    }
    if (colsByTable.get('settings')?.has('value')) {
      if (activeUpdated) {
        const res = await client.query(
          `INSERT INTO settings (key, value, updated_at)
           VALUES ('active_vm', $1, $2)
           ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at`,
          [JSON.stringify(toId), now],
        )
        if ((res.rowCount || 0) > 0) mutated.add('settings')
      } else {
        const res = await client.query(
          "UPDATE settings SET value = $1, updated_at = $2 WHERE key = 'active_vm' AND value = $3",
          [JSON.stringify(toId), now, JSON.stringify(fromId)],
        )
        if ((res.rowCount || 0) > 0) mutated.add('settings')
      }
    }
    if (mirrorVm && colsByTable.has('vms')) {
      const p = buildSafeVmRowParams(mirrorVm, mtimeMs, now)
      await client.query(PG_VMS_UPSERT_SQL, vmRowParamArray(p))
      await client.query('DELETE FROM vms WHERE id = $1', [fromId])
      mutated.add('vms')
    }
  })
  if (mutated.size > 0) {
    notifyPrimaryTablesMutated(conn, [...mutated])
  }
  getActiveCodexRuntimeStore()?.retargetVmId?.(fromId, toId)
}

/**
 * Move `vms/<from>` and `<from>.json` onto `to`.
 * `discardContainer(fromId)` runs first so a still-running container can refuse
 * the rename before any file moves.
 */
export function renameVmId(projectRoot, fromId, toId, { discardContainer } = {}) {
  const parsed = parseVmRenameId(toId)
  if (!parsed.ok) return { ok: false, status: 400, code: 'invalid_id', message: parsed.error }
  const nextId = parsed.value
  if (nextId === fromId) return { ok: true, id: fromId, unchanged: true }

  const dir = path.join(projectRoot, 'vms')
  const fromFile = path.join(dir, `${fromId}.json`)
  const toFile = path.join(dir, `${nextId}.json`)
  const fromHome = path.join(dir, fromId)
  const toHome = path.join(dir, nextId)
  if (!fs.existsSync(fromFile)) {
    return { ok: false, status: 404, code: 'vm_not_found', message: 'vm not found' }
  }
  let vm
  try {
    vm = JSON.parse(fs.readFileSync(fromFile, 'utf8'))
  } catch {
    return { ok: false, status: 404, code: 'vm_not_found', message: 'vm not found' }
  }
  const blocked = vmRenameBlock(vm, { trustLiveContainerCheck: Boolean(discardContainer) })
  if (blocked) return { ok: false, ...blocked }
  if (
    fs.existsSync(toFile) ||
    fs.existsSync(toHome) ||
    findVmContainerNameCollision(dir, nextId, { excludeId: fromId })
  ) {
    return { ok: false, status: 409, code: 'vm_id_taken', message: '这个编号已经有槽' }
  }
  if (discardContainer) {
    const discarded = discardContainer(fromId)
    if (!discarded?.ok) {
      return {
        ok: false,
        status: 409,
        code: discarded.code || 'container_remove_failed',
        message: discarded.error || '移除旧容器失败',
      }
    }
  }

  let moved = false
  let retargeted = false
  let previousActive = null
  const activeFile = path.join(dir, 'active.json')
  const nextRuntime =
    vm.runtime && typeof vm.runtime === 'object' && vm.runtime.stopped === false
      ? { ...vm.runtime, stopped: true, pid: null, ip: null }
      : vm.runtime
  const next = {
    ...vm,
    ...(nextRuntime !== vm.runtime ? { runtime: nextRuntime } : {}),
    id: nextId,
    updated_at: new Date().toISOString(),
  }
  try {
    if (fs.existsSync(fromHome)) {
      fs.renameSync(fromHome, toHome)
      moved = true
    }
    writeJsonNoHook(toFile, next, { mode: 0o600 })
    fs.unlinkSync(fromFile)
    invalidateReadCache(fromFile)
    invalidateVmSlotReadCache(projectRoot, fromId)
    if (fs.existsSync(activeFile)) {
      const active = JSON.parse(fs.readFileSync(activeFile, 'utf8'))
      if (active?.active_vm === fromId) {
        previousActive = active
        writeJsonNoHook(activeFile, { ...active, active_vm: nextId, updated_at: next.updated_at })
      }
    }
    const mtimeMs = fs.statSync(toFile, { throwIfNoEntry: false })?.mtimeMs ?? null
    retargetVmId(fromId, nextId, {
      mirrorVm: next,
      mtimeMs,
      activeUpdated: Boolean(previousActive),
    })
    retargeted = true
    return { ok: true, id: nextId, vm: next }
  } catch {
    if (retargeted) {
      try {
        const mtimeMs = fs.statSync(fromFile, { throwIfNoEntry: false })?.mtimeMs ?? null
        retargetVmId(nextId, fromId, { mirrorVm: vm, mtimeMs })
      } catch {}
    }
    if (moved && fs.existsSync(toHome) && !fs.existsSync(fromHome)) {
      try {
        fs.renameSync(toHome, fromHome)
      } catch {}
    }
    if (previousActive) {
      try {
        writeJsonNoHook(activeFile, previousActive)
      } catch {}
    }
    if (!fs.existsSync(fromFile)) {
      try {
        writeJsonNoHook(fromFile, vm, { mode: 0o600 })
      } catch {}
    }
    if (fs.existsSync(toFile)) {
      try {
        fs.unlinkSync(toFile)
      } catch {}
    }
    invalidateReadCache(toFile)
    invalidateVmSlotReadCache(projectRoot, nextId)
    return {
      ok: false,
      status: 500,
      code: 'vm_rename_failed',
      message: '改编号失败，槽位文件已保持原编号',
    }
  }
}

/** Async PG-native variant of `renameVmId` (falls back to sync SQLite retarget when not on PG). */
export async function renameVmIdAsync(projectRoot, fromId, toId, { discardContainer, db = null, pgPool = null } = {}) {
  const parsed = parseVmRenameId(toId)
  if (!parsed.ok) return { ok: false, status: 400, code: 'invalid_id', message: parsed.error }
  const nextId = parsed.value
  if (nextId === fromId) return { ok: true, id: fromId, unchanged: true }

  const dir = path.join(projectRoot, 'vms')
  const fromFile = path.join(dir, `${fromId}.json`)
  const toFile = path.join(dir, `${nextId}.json`)
  const fromHome = path.join(dir, fromId)
  const toHome = path.join(dir, nextId)
  if (!fs.existsSync(fromFile)) {
    return { ok: false, status: 404, code: 'vm_not_found', message: 'vm not found' }
  }
  let vm
  try {
    vm = JSON.parse(fs.readFileSync(fromFile, 'utf8'))
  } catch {
    return { ok: false, status: 404, code: 'vm_not_found', message: 'vm not found' }
  }
  const blocked = vmRenameBlock(vm, { trustLiveContainerCheck: Boolean(discardContainer) })
  if (blocked) return { ok: false, ...blocked }
  if (
    fs.existsSync(toFile) ||
    fs.existsSync(toHome) ||
    findVmContainerNameCollision(dir, nextId, { excludeId: fromId })
  ) {
    return { ok: false, status: 409, code: 'vm_id_taken', message: '这个编号已经有槽' }
  }
  if (discardContainer) {
    const discarded = discardContainer(fromId)
    if (!discarded?.ok) {
      return {
        ok: false,
        status: 409,
        code: discarded.code || 'container_remove_failed',
        message: discarded.error || '移除旧容器失败',
      }
    }
  }

  let moved = false
  let retargeted = false
  let previousActive = null
  const activeFile = path.join(dir, 'active.json')
  const nextRuntime =
    vm.runtime && typeof vm.runtime === 'object' && vm.runtime.stopped === false
      ? { ...vm.runtime, stopped: true, pid: null, ip: null }
      : vm.runtime
  const next = {
    ...vm,
    ...(nextRuntime !== vm.runtime ? { runtime: nextRuntime } : {}),
    id: nextId,
    updated_at: new Date().toISOString(),
  }
  try {
    const conn = db || (isDbOpen() ? getDb() : null)
    const pool = resolveRepoPgPool(conn, pgPool)
    if (pool) {
      await flushVmDbSyncAsync().catch(() => {})
    }
    if (fs.existsSync(fromHome)) {
      fs.renameSync(fromHome, toHome)
      moved = true
    }
    writeJsonNoHook(toFile, next, { mode: 0o600 })
    fs.unlinkSync(fromFile)
    invalidateReadCache(fromFile)
    invalidateVmSlotReadCache(projectRoot, fromId)
    if (fs.existsSync(activeFile)) {
      const active = JSON.parse(fs.readFileSync(activeFile, 'utf8'))
      if (active?.active_vm === fromId) {
        previousActive = active
        writeJsonNoHook(activeFile, { ...active, active_vm: nextId, updated_at: next.updated_at })
      }
    }
    const mtimeMs = fs.statSync(toFile, { throwIfNoEntry: false })?.mtimeMs ?? null
    await retargetVmIdAsync(fromId, nextId, {
      db: conn,
      pgPool: pool,
      mirrorVm: next,
      mtimeMs,
      activeUpdated: Boolean(previousActive),
    })
    retargeted = true
    return { ok: true, id: nextId, vm: next }
  } catch {
    if (retargeted) {
      try {
        const mtimeMs = fs.statSync(fromFile, { throwIfNoEntry: false })?.mtimeMs ?? null
        await retargetVmIdAsync(nextId, fromId, { db, pgPool, mirrorVm: vm, mtimeMs })
      } catch {}
    }
    if (moved && fs.existsSync(toHome) && !fs.existsSync(fromHome)) {
      try {
        fs.renameSync(toHome, fromHome)
      } catch {}
    }
    if (previousActive) {
      try {
        writeJsonNoHook(activeFile, previousActive)
      } catch {}
    }
    if (!fs.existsSync(fromFile)) {
      try {
        writeJsonNoHook(fromFile, vm, { mode: 0o600 })
      } catch {}
    }
    if (fs.existsSync(toFile)) {
      try {
        fs.unlinkSync(toFile)
      } catch {}
    }
    invalidateReadCache(toFile)
    invalidateVmSlotReadCache(projectRoot, nextId)
    return {
      ok: false,
      status: 500,
      code: 'vm_rename_failed',
      message: '改编号失败，槽位文件已保持原编号',
    }
  }
}
