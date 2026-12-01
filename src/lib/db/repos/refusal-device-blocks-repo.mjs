import { createHash } from 'node:crypto'
import { getDb, getPgPool, withSavepoint } from '../database.mjs'

export const DEFAULT_DEVICE_BLOCK_PRUNE_RETENTION_MS = 30 * 24 * 60 * 60 * 1000

function normalizeNowIso(nowIso) {
  if (typeof nowIso === 'string' && nowIso.trim()) return nowIso.trim()
  if (typeof nowIso === 'number' && Number.isFinite(nowIso)) return new Date(nowIso).toISOString()
  if (nowIso instanceof Date) return nowIso.toISOString()
  return new Date().toISOString()
}

function isFkConstraintError(err) {
  if (!err) return false
  const code = String(err.code || err.pgCode || '')
  if (code === '23503' || code === 'SQLITE_CONSTRAINT_FOREIGNKEY') return true
  return /foreign key constraint/i.test(String(err.message || ''))
}

function subjectKey(identity, kind, value = kind === 'session' ? identity.sessionId : identity.deviceId) {
  return value
    ? 'risk:' +
        createHash('sha256')
          .update(JSON.stringify([identity.principal || '', kind, value]))
          .digest('hex')
    : ''
}

function rowToRec(row) {
  if (!row) return null
  return {
    device_id: row.device_id,
    first_seen_at: row.first_seen_at,
    last_seen_at: row.last_seen_at,
    hit_count: Number(row.hit_count) || 0,
    source_request_id: row.source_request_id,
    fingerprint: row.fingerprint,
    reason: row.reason,
    subject_kind: row.subject_kind,
    identity_value: row.identity_value || row.device_id,
    session_id: row.session_id,
    violations: Number(row.violations),
    expires_at: row.expires_at,
  }
}

export class RefusalDeviceBlocksRepo {
  constructor(db = getDb()) {
    this.db = db
    this._get = db.prepare('SELECT * FROM refusal_device_blocks WHERE device_id = ?')
    this._getForUpdate = undefined
    this._alias = db.prepare('SELECT device_key FROM risk_device_aliases WHERE alias_key = ?')
    this._bindAlias = db.prepare(`
      INSERT INTO risk_device_aliases (alias_key, device_key)
      SELECT CAST(? AS TEXT), CAST(? AS TEXT)
      WHERE EXISTS (SELECT 1 FROM refusal_device_blocks WHERE device_id = ?)
      ON CONFLICT(alias_key) DO NOTHING
    `)
    this._insert = db.prepare(`
      INSERT INTO refusal_device_blocks (
        device_id, first_seen_at, last_seen_at, hit_count,
        source_request_id, fingerprint, reason
      ) VALUES (?, ?, ?, 0, ?, ?, ?)
      ON CONFLICT(device_id) DO UPDATE SET
        last_seen_at = excluded.last_seen_at,
        source_request_id = COALESCE(refusal_device_blocks.source_request_id, excluded.source_request_id),
        fingerprint = COALESCE(refusal_device_blocks.fingerprint, excluded.fingerprint),
        reason = COALESCE(refusal_device_blocks.reason, excluded.reason)
    `)
    this._hit = db.prepare(`
      UPDATE refusal_device_blocks SET hit_count = hit_count + 1, last_seen_at = ?
      WHERE device_id = ?
    `)
    this._violation = db.prepare(`
      INSERT INTO refusal_device_blocks (
        device_id, first_seen_at, last_seen_at, source_request_id, fingerprint, reason,
        subject_kind, identity_value, session_id, violations, expires_at
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
      ON CONFLICT(device_id) DO UPDATE SET
        last_seen_at = excluded.last_seen_at,
        source_request_id = excluded.source_request_id,
        fingerprint = excluded.fingerprint,
        reason = excluded.reason,
        session_id = excluded.session_id,
        violations = CASE
          WHEN refusal_device_blocks.violations > excluded.violations THEN refusal_device_blocks.violations
          ELSE excluded.violations
        END,
        expires_at = CASE
          WHEN refusal_device_blocks.expires_at IS NULL THEN NULL
          WHEN excluded.expires_at IS NULL THEN NULL
          ELSE excluded.expires_at
        END
    `)
    this._blockSessionUpsert = db.prepare(`
      INSERT INTO refusal_device_blocks (
        device_id, first_seen_at, last_seen_at, source_request_id, fingerprint, reason,
        subject_kind, identity_value, session_id, violations, expires_at
      ) VALUES (?, ?, ?, ?, ?, ?, 'session', ?, ?, 1, ?)
      ON CONFLICT(device_id) DO UPDATE SET
        last_seen_at = CASE
          WHEN refusal_device_blocks.expires_at IS NULL THEN refusal_device_blocks.last_seen_at
          ELSE excluded.last_seen_at
        END,
        source_request_id = CASE
          WHEN refusal_device_blocks.expires_at IS NULL THEN refusal_device_blocks.source_request_id
          ELSE excluded.source_request_id
        END,
        fingerprint = CASE
          WHEN refusal_device_blocks.expires_at IS NULL THEN refusal_device_blocks.fingerprint
          ELSE excluded.fingerprint
        END,
        reason = CASE
          WHEN refusal_device_blocks.expires_at IS NULL THEN refusal_device_blocks.reason
          ELSE excluded.reason
        END,
        session_id = CASE
          WHEN refusal_device_blocks.expires_at IS NULL THEN refusal_device_blocks.session_id
          ELSE excluded.session_id
        END,
        violations = CASE
          WHEN refusal_device_blocks.expires_at IS NULL THEN refusal_device_blocks.violations
          WHEN refusal_device_blocks.expires_at > excluded.last_seen_at
            THEN CASE WHEN COALESCE(refusal_device_blocks.violations, 0) > 0 THEN refusal_device_blocks.violations ELSE 1 END
          ELSE COALESCE(refusal_device_blocks.violations, 0) + 1
        END,
        expires_at = CASE
          WHEN refusal_device_blocks.expires_at IS NULL THEN NULL
          WHEN excluded.expires_at IS NULL THEN NULL
          WHEN refusal_device_blocks.expires_at > excluded.expires_at THEN refusal_device_blocks.expires_at
          ELSE excluded.expires_at
        END
      WHERE refusal_device_blocks.expires_at IS NOT NULL
    `)
    this._list = db.prepare(`
      SELECT * FROM refusal_device_blocks
      WHERE expires_at IS NULL OR expires_at > ?
      ORDER BY last_seen_at DESC, device_id
      LIMIT ?
    `)
    this._count = db.prepare(`
      SELECT COUNT(*) AS n FROM refusal_device_blocks
      WHERE expires_at IS NULL OR expires_at > ?
    `)
    this._pruneExpired = db.prepare(`
      DELETE FROM refusal_device_blocks
      WHERE device_id IN (
        SELECT device_id FROM refusal_device_blocks
        WHERE expires_at IS NOT NULL AND expires_at <= ?
        ORDER BY expires_at ASC
        LIMIT ?
      )
    `)
    this._remove = db.prepare('DELETE FROM refusal_device_blocks WHERE device_id = ?')
    this._removeSessionByValue = db.prepare(
      "DELETE FROM refusal_device_blocks WHERE subject_kind = 'session' AND (identity_value = ? OR session_id = ?)",
    )
    this._clear = db.prepare('DELETE FROM refusal_device_blocks')
    this._clearSessions = db.prepare("DELETE FROM refusal_device_blocks WHERE subject_kind = 'session'")
  }

  _resolvePgPool() {
    if (this.db?.pgPool && typeof this.db.pgPool.query === 'function') return this.db.pgPool
    if (this.db?.engine === 'postgres') {
      const pool = getPgPool()
      if (pool && typeof pool.query === 'function') return pool
    }
    return null
  }

  _lockRowForUpdate(deviceId) {
    if (this.db?.engine !== 'postgres' || !deviceId) return
    if (this._getForUpdate === undefined) {
      try {
        this._getForUpdate = this.db.prepare(
          'SELECT device_id FROM refusal_device_blocks WHERE device_id = ? FOR UPDATE',
        )
      } catch {
        this._getForUpdate = null
      }
    }
    if (!this._getForUpdate) return
    try {
      this._getForUpdate.get(deviceId)
    } catch {
      this._getForUpdate = null
    }
  }

  get(deviceId) {
    const id = String(deviceId || '').trim()
    if (!id) return null
    return rowToRec(this._get.get(id))
  }

  findBan(identity, now = Date.now(), accepts = () => true) {
    const sessionKey = subjectKey(identity, 'session')
    const session = sessionKey && this.get(sessionKey)
    if (
      session?.subject_kind === 'session' &&
      accepts(session) &&
      (!session.expires_at || Date.parse(session.expires_at) > now)
    ) {
      return session
    }
    for (const { key, value } of this.deviceSubjects(identity)) {
      const device = this.get(key)
      if (
        device?.subject_kind === 'device' &&
        accepts(device) &&
        (!device.expires_at || Date.parse(device.expires_at) > now)
      )
        return device
      const legacy = this._get.get(value)
      if (legacy && !legacy.identity_value && accepts(legacy)) return rowToRec(legacy)
    }
    return null
  }

  deviceSubjects(identity) {
    return [...new Set([identity.deviceId, identity.machineId].filter(Boolean))].map((value) => {
      const alias = subjectKey(identity, 'device', value)
      return { alias, key: this._alias.get(alias)?.device_key || alias, value }
    })
  }

  blockSession(
    identity,
    { requestId = null, fingerprint = null, reason = 'upstream_400', ttlMs = 10 * 60_000, now = Date.now() } = {},
  ) {
    if (!identity?.sessionId) return null
    const sessionKey = subjectKey(identity, 'session')
    if (!sessionKey) return null
    const at = new Date(now).toISOString()
    const why = String(reason || 'upstream_400').slice(0, 160)
    const durationMs = Number(ttlMs)
    const expiresAt = Number.isFinite(durationMs) && durationMs > 0 ? new Date(now + durationMs).toISOString() : null
    // Single atomic UPSERT protects permanent session bans (expires_at IS NULL)
    // from being downgraded under concurrent PostgreSQL READ COMMITTED writes.
    this._blockSessionUpsert.run(
      sessionKey,
      at,
      at,
      requestId,
      fingerprint,
      why,
      identity.sessionId,
      identity.sessionId,
      expiresAt,
    )
    return this.get(sessionKey)
  }

  recordViolation(
    identity,
    { requestId = null, fingerprint = null, reason = 'refusal_guard', steps, now = Date.now(), accepts },
  ) {
    if (!identity.deviceId && !identity.machineId && !identity.sessionId) return null
    const sessionKey = subjectKey(identity, 'session')
    const at = new Date(now).toISOString()
    const why = String(reason).slice(0, 160)
    this.db.exec('BEGIN IMMEDIATE')
    try {
      const preSubjects = this.deviceSubjects(identity)
      if (this.db?.engine === 'postgres') {
        const lockKeys = [...new Set([sessionKey, ...preSubjects.map((s) => s.key)].filter(Boolean))].sort()
        for (const k of lockKeys) this._lockRowForUpdate(k)
      }
      const rawExisting = this.findBan(identity, now, accepts)
      // A temporary session cooldown (e.g. 10m upstream_400) must not block
      // recording a device strike or upgrading the session ban to permanent.
      const existing = rawExisting?.subject_kind === 'session' && rawExisting.expires_at ? null : rawExisting
      const subjects = this.deviceSubjects(identity)
      const prior = subjects.map(({ key }) => this._get.get(key)).find(Boolean)
      const deviceKey =
        existing?.subject_kind === 'device' && existing.identity_value !== existing.device_id
          ? existing.device_id
          : prior?.device_id || subjects[0]?.key
      const violations = existing?.violations || (prior?.violations || 0) + 1
      const minutes = steps[Math.min(violations, steps.length) - 1]
      const expiresAt = minutes === 0 ? null : new Date(now + minutes * 60_000).toISOString()
      if (deviceKey && !existing) {
        this._violation.run(
          deviceKey,
          at,
          at,
          requestId,
          fingerprint,
          why,
          'device',
          prior?.identity_value || identity.deviceId || identity.machineId,
          identity.sessionId || null,
          violations,
          expiresAt,
        )
      }
      if (deviceKey && (!existing || existing.device_id === deviceKey)) {
        for (const { alias, key } of subjects) {
          if (alias !== deviceKey && !this._get.get(key)) {
            try {
              withSavepoint(this.db, 'risk_alias', () => {
                this._bindAlias.run(alias, deviceKey, deviceKey)
              })
            } catch (err) {
              if (!isFkConstraintError(err)) throw err
            }
          }
        }
      }
      const priorSession = sessionKey && this._get.get(sessionKey)
      const priorSessionTemporary = Boolean(priorSession?.expires_at)
      if (sessionKey && (!priorSession || priorSessionTemporary || (accepts && !accepts(priorSession)))) {
        this._violation.run(
          sessionKey,
          at,
          at,
          requestId,
          fingerprint,
          why,
          'session',
          identity.sessionId,
          identity.sessionId,
          violations,
          null,
        )
      }
      this.db.exec('COMMIT')
      return existing || this.get(deviceKey || sessionKey)
    } catch (error) {
      try {
        this.db.exec('ROLLBACK')
      } catch {}
      throw error
    }
  }

  block({ deviceId, requestId = null, fingerprint = null, reason = 'refusal_guard' } = {}) {
    const id = String(deviceId || '').trim()
    if (!id) return null
    const now = new Date().toISOString()
    this._insert.run(id, now, now, requestId, fingerprint, reason ? String(reason).slice(0, 80) : null)
    return this.get(id)
  }

  hit(deviceId) {
    const id = String(deviceId || '').trim()
    if (!id) return null
    this._hit.run(new Date().toISOString(), id)
    return this.get(id)
  }

  /** Lightweight fire-and-forget hit counter (async PG pool when available, single UPDATE on SQLite). */
  recordHit(deviceId) {
    const id = String(deviceId || '').trim()
    if (!id) return
    const nowIso = new Date().toISOString()
    const pool = this._resolvePgPool()
    if (pool) {
      pool
        .query('UPDATE refusal_device_blocks SET hit_count = hit_count + 1, last_seen_at = $1 WHERE device_id = $2', [
          nowIso,
          id,
        ])
        .catch((err) => {
          console.warn('[risk-audit] async device ban hit update failed:', err?.message || err)
        })
      return
    }
    this._hit.run(nowIso, id)
  }

  list(limit = 200, nowIso = new Date().toISOString()) {
    const n = Math.min(500, Math.max(1, Number(limit) || 200))
    return this._list.all(normalizeNowIso(nowIso), n).map(rowToRec)
  }

  async listAsync(limit = 200, nowIso = new Date().toISOString()) {
    const n = Math.min(500, Math.max(1, Number(limit) || 200))
    const cutoff = normalizeNowIso(nowIso)
    const pool = this._resolvePgPool()
    if (pool) {
      const res = await pool.query(
        `SELECT * FROM refusal_device_blocks
         WHERE expires_at IS NULL OR expires_at > $1
         ORDER BY last_seen_at DESC, device_id
         LIMIT $2`,
        [cutoff, n],
      )
      return (res?.rows || []).map(rowToRec)
    }
    return this.list(n, cutoff)
  }

  count(nowIso = new Date().toISOString()) {
    return Number(this._count.get(normalizeNowIso(nowIso))?.n) || 0
  }

  async countAsync(nowIso = new Date().toISOString()) {
    const cutoff = normalizeNowIso(nowIso)
    const pool = this._resolvePgPool()
    if (pool) {
      const res = await pool.query(
        'SELECT COUNT(*) AS n FROM refusal_device_blocks WHERE expires_at IS NULL OR expires_at > $1',
        [cutoff],
      )
      return Number(res?.rows?.[0]?.n) || 0
    }
    return this.count(cutoff)
  }

  /**
   * Bounded batch GC for expired temporary device/session bans.
   * Keeps expired rows for `retentionMs` (default 30 days) after expiry so
   * device escalation counters (`violations`) and `risk_device_aliases`
   * (`ON DELETE CASCADE`) remain intact across cooldown windows.
   */
  async pruneExpired(
    nowIso = new Date().toISOString(),
    limit = 500,
    { retentionMs = DEFAULT_DEVICE_BLOCK_PRUNE_RETENTION_MS } = {},
  ) {
    const n = Math.min(5000, Math.max(1, Math.floor(Number(limit) || 500)))
    const nowMs = Date.parse(normalizeNowIso(nowIso))
    const rawRetention = Number(retentionMs)
    const retainMs =
      Number.isFinite(rawRetention) && rawRetention >= 0 ? rawRetention : DEFAULT_DEVICE_BLOCK_PRUNE_RETENTION_MS
    const cutoff = new Date(nowMs - retainMs).toISOString()
    const pool = this._resolvePgPool()
    if (pool) {
      const res = await pool.query(
        `DELETE FROM refusal_device_blocks
         WHERE device_id IN (
           SELECT device_id FROM refusal_device_blocks
           WHERE expires_at IS NOT NULL AND expires_at <= $1
           ORDER BY expires_at ASC
           LIMIT $2
         )`,
        [cutoff, n],
      )
      return Number(res?.rowCount) || 0
    }
    return Number(this._pruneExpired.run(cutoff, n)?.changes) || 0
  }

  remove(deviceId) {
    const id = String(deviceId || '').trim()
    if (!id) return false
    return this._remove.run(id).changes > 0
  }

  removeSessionByValue(sessionId) {
    const id = String(sessionId || '').trim()
    if (!id) return false
    return this._removeSessionByValue.run(id, id).changes > 0
  }

  clear() {
    return this._clear.run().changes
  }

  clearSessions() {
    return this._clearSessions.run().changes
  }
}
