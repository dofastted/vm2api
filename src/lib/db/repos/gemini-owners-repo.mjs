/**
 * gemini_environment_owners repository — SSOT mapping between host-managed
 * Gemini environment IDs and their tenant/supplier owner_user_id.
 *
 * Absence of a row means the environment belongs to the platform (admin) domain.
 */

import { getDb } from '../database.mjs'
import { notifyPrimaryTablesMutated, resolveRepoPgPool } from '../pg/repo-helper.mjs'

function normalizeOwner(value) {
  const s = String(value || '').trim()
  return s || null
}

// getOwner is called once per environment while building panel and integration views, and each call was a
// synchronous round trip to PostgreSQL on the main thread. One owner snapshot per second serves all of them;
// this controller's own writes drop it at once.
const OWNER_SNAPSHOT_TTL_MS = 1_000

function isMissingTableError(err) {
  if (!err) return false
  if (err.code === '42P01') return true
  return /no such table|does not exist/i.test(String(err.message || ''))
}

export class GeminiOwnersRepo {
  constructor(db = getDb(), { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool
    this._get = db.prepare('SELECT env_id, owner_user_id, created_at FROM gemini_environment_owners WHERE env_id = ?')
    this._list = db.prepare('SELECT env_id, owner_user_id, created_at FROM gemini_environment_owners')
    this._listByOwner = db.prepare(
      'SELECT env_id, owner_user_id, created_at FROM gemini_environment_owners WHERE owner_user_id = ?',
    )
    this._upsert = db.prepare(`
      INSERT INTO gemini_environment_owners (env_id, owner_user_id, created_at)
      VALUES (?, ?, ?)
      ON CONFLICT(env_id) DO UPDATE SET owner_user_id = excluded.owner_user_id
      WHERE gemini_environment_owners.owner_user_id <> excluded.owner_user_id
    `)
    this._delete = db.prepare('DELETE FROM gemini_environment_owners WHERE env_id = ?')
    this._ownerSnapshot = null
    this._ownerSnapshotAt = 0
    this._now = Date.now
  }

  _invalidateOwnerSnapshot() {
    this._ownerSnapshot = null
    this._ownerSnapshotAt = 0
  }

  getOwner(envId) {
    const id = String(envId || '').trim()
    if (!id) return null
    const ts = this._now()
    if (!this._ownerSnapshot || ts - this._ownerSnapshotAt >= OWNER_SNAPSHOT_TTL_MS || ts < this._ownerSnapshotAt) {
      this._ownerSnapshot = this.ownerMap()
      this._ownerSnapshotAt = ts
    }
    return this._ownerSnapshot.get(id) ?? null
  }

  setOwner(envId, ownerUserId) {
    const id = String(envId || '').trim()
    if (!id) return null
    const owner = normalizeOwner(ownerUserId)
    this._invalidateOwnerSnapshot()
    if (!owner) {
      if ((this._delete.run(id)?.changes || 0) > 0) {
        notifyPrimaryTablesMutated(this.db, ['gemini_environment_owners'])
      }
      return null
    }
    const res = this._upsert.run(id, owner, new Date().toISOString())
    if ((res?.changes || 0) > 0) {
      notifyPrimaryTablesMutated(this.db, ['gemini_environment_owners'])
    }
    return owner
  }

  remove(envId) {
    const id = String(envId || '').trim()
    if (!id) return false
    this._invalidateOwnerSnapshot()
    const removed = (this._delete.run(id)?.changes || 0) > 0
    if (removed) notifyPrimaryTablesMutated(this.db, ['gemini_environment_owners'])
    return removed
  }

  ownerMap() {
    const out = new Map()
    try {
      for (const row of this._list.all()) {
        const owner = normalizeOwner(row?.owner_user_id)
        if (row?.env_id && owner) out.set(String(row.env_id), owner)
      }
    } catch (err) {
      if (isMissingTableError(err)) return out
      throw err
    }
    return out
  }

  listEnvIdsByOwner(ownerUserId) {
    const owner = normalizeOwner(ownerUserId)
    if (!owner) return []
    try {
      return this._listByOwner.all(owner).map((r) => String(r.env_id))
    } catch (err) {
      if (isMissingTableError(err)) return []
      throw err
    }
  }

  _resolvePgPool() {
    return resolveRepoPgPool(this.db, this._pgPool)
  }

  async getOwnerAsync(envId) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.getOwner(envId)
    const id = String(envId || '').trim()
    if (!id) return null
    try {
      const { rows } = await pgPool.query(
        'SELECT env_id, owner_user_id, created_at FROM gemini_environment_owners WHERE env_id = $1',
        [id],
      )
      return normalizeOwner(rows[0]?.owner_user_id)
    } catch (err) {
      if (isMissingTableError(err)) return null
      throw err
    }
  }

  async setOwnerAsync(envId, ownerUserId) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.setOwner(envId, ownerUserId)
    const id = String(envId || '').trim()
    if (!id) return null
    const owner = normalizeOwner(ownerUserId)
    if (!owner) {
      const res = await pgPool.query('DELETE FROM gemini_environment_owners WHERE env_id = $1', [id])
      this._invalidateOwnerSnapshot()
      if ((res?.rowCount || 0) > 0) {
        notifyPrimaryTablesMutated(this.db, ['gemini_environment_owners'])
      }
      return null
    }
    const res = await pgPool.query(
      `INSERT INTO gemini_environment_owners (env_id, owner_user_id, created_at)
       VALUES ($1, $2, $3)
       ON CONFLICT(env_id) DO UPDATE SET owner_user_id = EXCLUDED.owner_user_id
       WHERE gemini_environment_owners.owner_user_id <> EXCLUDED.owner_user_id`,
      [id, owner, new Date().toISOString()],
    )
    this._invalidateOwnerSnapshot()
    if ((res?.rowCount || 0) > 0) {
      notifyPrimaryTablesMutated(this.db, ['gemini_environment_owners'])
    }
    return owner
  }

  async removeAsync(envId) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.remove(envId)
    const id = String(envId || '').trim()
    if (!id) return false
    const res = await pgPool.query('DELETE FROM gemini_environment_owners WHERE env_id = $1', [id])
    this._invalidateOwnerSnapshot()
    const removed = (res?.rowCount || 0) > 0
    if (removed) notifyPrimaryTablesMutated(this.db, ['gemini_environment_owners'])
    return removed
  }

  async ownerMapAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.ownerMap()
    const out = new Map()
    try {
      const { rows } = await pgPool.query('SELECT env_id, owner_user_id, created_at FROM gemini_environment_owners')
      for (const row of rows) {
        const owner = normalizeOwner(row?.owner_user_id)
        if (row?.env_id && owner) out.set(String(row.env_id), owner)
      }
    } catch (err) {
      if (isMissingTableError(err)) return out
      throw err
    }
    return out
  }

  async listEnvIdsByOwnerAsync(ownerUserId) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.listEnvIdsByOwner(ownerUserId)
    const owner = normalizeOwner(ownerUserId)
    if (!owner) return []
    try {
      const { rows } = await pgPool.query(
        'SELECT env_id, owner_user_id, created_at FROM gemini_environment_owners WHERE owner_user_id = $1',
        [owner],
      )
      return rows.map((r) => String(r.env_id))
    } catch (err) {
      if (isMissingTableError(err)) return []
      throw err
    }
  }
}
