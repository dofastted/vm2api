/**
 * settings repository — key → JSON value store.
 * Used for: legacy_import_done, backup_schedule, proxy_pool_config, active_vm …
 */

import { DB_INSTANCE_ID, getDb, isDbOpen } from '../database.mjs'
import { getCacheRuntime } from '../../cache/index.mjs'

let lastPrimaryDbId = null

function cloneSettingValue(value) {
  if (value === null || typeof value !== 'object') return value
  return structuredClone(value)
}

function isPrimaryDb(db) {
  if (!isDbOpen() || db !== getDb()) return false
  const dbId = db?.[DB_INSTANCE_ID] || null
  if (dbId && lastPrimaryDbId && dbId !== lastPrimaryDbId) {
    getCacheRuntime()
      .entity.invalidateSettings()
      .catch(() => {})
  }
  if (dbId) lastPrimaryDbId = dbId
  return true
}

export class SettingsRepo {
  constructor(db = getDb()) {
    this.db = db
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

  _readParsedEntry(key) {
    const row = this._get.get(key)
    if (!row) return { found: false, value: null }
    try {
      return { found: true, value: JSON.parse(row.value) }
    } catch {
      return { found: false, value: null }
    }
  }

  get(key, fallback = null) {
    if (key != null && key !== '' && isPrimaryDb(this.db)) {
      const entry = getCacheRuntime().entity.getSettingSync(String(key), () => this._readParsedEntry(key))
      if (!entry || !entry.found) return fallback
      return cloneSettingValue(entry.value)
    }
    const entry = this._readParsedEntry(key)
    return entry.found ? entry.value : fallback
  }

  set(key, value) {
    this._set.run(key, JSON.stringify(value), new Date().toISOString())
    if (isPrimaryDb(this.db)) {
      getCacheRuntime()
        .entity.invalidateSettings()
        .catch(() => {})
    }
    return value
  }

  /**
   * Concurrency-safe first-writer-wins insert across SQLite and PostgreSQL 18.
   * Always returns the persisted value actually stored in the DB so concurrent
   * cold-start instances converge on the same key.
   */
  setIfAbsent(key, value) {
    const res = this._setIfAbsent.run(key, JSON.stringify(value), new Date().toISOString())
    const entry = this._readParsedEntry(key)
    if (res?.changes > 0 && isPrimaryDb(this.db)) {
      getCacheRuntime()
        .entity.invalidateSettings()
        .catch(() => {})
    }
    return entry.found ? entry.value : value
  }

  has(key) {
    return !!this._get.get(key)
  }

  remove(key) {
    this._del.run(key)
    if (isPrimaryDb(this.db)) {
      getCacheRuntime()
        .entity.invalidateSettings()
        .catch(() => {})
    }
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
}
