/**
 * settings repository — key → JSON value store.
 * Used for: legacy_import_done, backup_schedule, proxy_pool_config, active_vm …
 */

import { DB_INSTANCE_ID, getDb, isDbOpen } from '../database.mjs'
import { notifyPrimaryTablesMutated, resolveRepoPgPool } from '../pg/repo-helper.mjs'
import { getCacheRuntime } from '../../cache/index.mjs'

let lastPrimaryDbId = null

function cloneSettingValue(value) {
  if (value === null || typeof value !== 'object') return value
  return structuredClone(value)
}

function normalizeStoredSettingValue(value) {
  return value === undefined ? null : value
}

function isPrimaryDb(db) {
  if (!isDbOpen() || db !== getDb()) return false
  const dbId = db?.[DB_INSTANCE_ID] || null
  if (dbId && lastPrimaryDbId && dbId !== lastPrimaryDbId) {
    getCacheRuntime()
      ?.entity?.invalidateSettings()
      ?.catch(() => {})
  }
  if (dbId) lastPrimaryDbId = dbId
  return true
}

function parseSettingRow(row) {
  if (!row) return { found: false, value: null }
  try {
    return { found: true, value: JSON.parse(row.value) }
  } catch {
    return { found: false, value: null }
  }
}

function isSettingEntryFound(entry) {
  if (!entry || typeof entry !== 'object') return false
  if (entry.found === true) return true
  // Backward compatibility with legacy Redis entries shaped as `{ value }` (without `found`).
  if (entry.found === undefined && !entry.__missing && Object.hasOwn(entry, 'value')) return true
  return false
}

export class SettingsRepo {
  constructor(db = getDb(), { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool || null
    this._get = db.prepare('SELECT value FROM settings WHERE key = ?')
    this._set = db.prepare(`
      INSERT INTO settings (key, value, updated_at) VALUES (?, ?, ?)
      ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
    `)
    this._setIfAbsent = db.prepare(`
      INSERT INTO settings (key, value, updated_at) VALUES (?, ?, ?)
      ON CONFLICT(key) DO NOTHING
    `)
    this._del = db.prepare('DELETE FROM settings WHERE key = ?')
    this._all = db.prepare('SELECT key, value, updated_at FROM settings ORDER BY key')
  }

  _resolvePgPool() {
    return resolveRepoPgPool(this.db, this._pgPool)
  }

  _invalidateSettingKey(key) {
    if (!isPrimaryDb(this.db)) return
    const entity = getCacheRuntime()?.entity
    if (!entity) return
    const p = key != null && key !== '' ? entity.invalidateSetting(String(key)) : entity.invalidateSettings()
    p?.catch(() => {})
  }

  _notifyPgMutated() {
    if (!isPrimaryDb(this.db)) return
    notifyPrimaryTablesMutated(this.db, ['settings'])
  }

  _readParsedEntry(key) {
    return parseSettingRow(this._get.get(key))
  }

  async _readParsedEntryAsync(key) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this._readParsedEntry(key)
    const res = await pgPool.query('SELECT value FROM settings WHERE key = $1', [key])
    return parseSettingRow(res?.rows?.[0] || null)
  }

  get(key, fallback = null) {
    if (key != null && key !== '' && isPrimaryDb(this.db)) {
      const entity = getCacheRuntime()?.entity
      if (entity) {
        const entry = entity.getSettingSync(String(key), () => this._readParsedEntry(key))
        if (!isSettingEntryFound(entry)) return fallback
        return cloneSettingValue(entry.value)
      }
    }
    const entry = this._readParsedEntry(key)
    return entry.found ? cloneSettingValue(entry.value) : fallback
  }

  async getAsync(key, fallback = null) {
    if (key != null && key !== '' && isPrimaryDb(this.db)) {
      const entity = getCacheRuntime()?.entity
      if (entity) {
        const entry = await entity.getSetting(String(key), () => this._readParsedEntryAsync(key))
        if (!isSettingEntryFound(entry)) return fallback
        return cloneSettingValue(entry.value)
      }
    }
    const entry = await this._readParsedEntryAsync(key)
    return entry.found ? cloneSettingValue(entry.value) : fallback
  }

  set(key, value) {
    const normalized = normalizeStoredSettingValue(value)
    this._set.run(key, JSON.stringify(normalized), new Date().toISOString())
    this._invalidateSettingKey(key)
    return cloneSettingValue(normalized)
  }

  async setAsync(key, value) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.set(key, value)
    const normalized = normalizeStoredSettingValue(value)
    await pgPool.query(
      `INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3)
       ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at`,
      [key, JSON.stringify(normalized), new Date().toISOString()],
    )
    this._notifyPgMutated()
    return cloneSettingValue(normalized)
  }

  /**
   * Concurrency-safe first-writer-wins insert across SQLite and PostgreSQL 18.
   * Always returns the persisted value actually stored in the DB so concurrent
   * cold-start instances converge on the same key.
   */
  setIfAbsent(key, value) {
    const normalized = normalizeStoredSettingValue(value)
    const res = this._setIfAbsent.run(key, JSON.stringify(normalized), new Date().toISOString())
    const entry = this._readParsedEntry(key)
    if (res?.changes > 0) this._invalidateSettingKey(key)
    return entry.found ? cloneSettingValue(entry.value) : cloneSettingValue(normalized)
  }

  async setIfAbsentAsync(key, value) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.setIfAbsent(key, value)
    const normalized = normalizeStoredSettingValue(value)
    const res = await pgPool.query(
      `INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3)
       ON CONFLICT (key) DO NOTHING`,
      [key, JSON.stringify(normalized), new Date().toISOString()],
    )
    const entry = await this._readParsedEntryAsync(key)
    if ((res?.rowCount || 0) > 0) this._notifyPgMutated()
    return entry.found ? cloneSettingValue(entry.value) : cloneSettingValue(normalized)
  }

  has(key) {
    return !!this._get.get(key)
  }

  async hasAsync(key) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.has(key)
    const res = await pgPool.query('SELECT 1 FROM settings WHERE key = $1 LIMIT 1', [key])
    return (res?.rowCount || 0) > 0
  }

  remove(key) {
    this._del.run(key)
    this._invalidateSettingKey(key)
  }

  async removeAsync(key) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.remove(key)
    await pgPool.query('DELETE FROM settings WHERE key = $1', [key])
    this._notifyPgMutated()
  }

  all() {
    const out = {}
    for (const row of this._all.all()) {
      try {
        out[row.key] = JSON.parse(row.value)
      } catch {
        out[row.key] = null
      }
    }
    return out
  }

  async allAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.all()
    const res = await pgPool.query('SELECT key, value, updated_at FROM settings ORDER BY key')
    const out = {}
    for (const row of res?.rows || []) {
      try {
        out[row.key] = JSON.parse(row.value)
      } catch {
        out[row.key] = null
      }
    }
    return out
  }

  /** Pre-warm primary settings into EntityCache L1 via a single async PG query. */
  async warmCacheAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool || !isPrimaryDb(this.db)) return 0
    const cache = getCacheRuntime()
    if (!cache?.client?.enabled) return 0
    const res = await pgPool.query('SELECT key, value FROM settings')
    let count = 0
    for (const row of res?.rows || []) {
      if (!row?.key) continue
      const entry = parseSettingRow(row)
      cache.entity.getSettingSync(String(row.key), () => entry)
      count += 1
    }
    return count
  }
}
