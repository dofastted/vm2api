/**
 * refusal_guards — persisted AUP fingerprints. Lookup before hop; remember after refusal.
 * signature is the user-text MinHash used for the 90% near-duplicate check.
 *
 * Maintains a per-DB in-process revision snapshot (pre-decoded MinHash signatures)
 * invalidated on local writes and cross-instance `risk:guards:` broadcasts so
 * `get()` and `nearest()` never full-scan `refusal_guards` on the request hot path.
 */
import { decodeSignature, REFUSAL_SIMILARITY, signatureSimilarity } from '../../core/refusal-similarity.mjs'
import { getCacheRuntime, registerLocalCacheClearer } from '../../cache/index.mjs'
import { getDb, getPgPool, isDbOpen } from '../database.mjs'

const GUARD_CACHE_PREFIX = 'risk:guards:'
const SNAPSHOT_TTL_MS = 60_000

let dbSnapshots = new WeakMap() // db -> { revision, loadedAt, byFingerprint, signatures }
const hookedClients = new WeakSet()
const pendingSelfRememberInvalidations = new WeakMap() // client -> count of in-flight self remember() broadcasts

function normalizeNowIso(nowIso) {
  if (typeof nowIso === 'string' && nowIso.trim()) return nowIso.trim()
  if (typeof nowIso === 'number' && Number.isFinite(nowIso)) return new Date(nowIso).toISOString()
  if (nowIso instanceof Date) return nowIso.toISOString()
  return new Date().toISOString()
}

function hasAutomaticDbInvalidation(db) {
  return Boolean(db && db.engine === 'postgres' && typeof db._onMutation === 'function' && isDbOpen() && db === getDb())
}

function incrementSelfRememberPending(client) {
  if (!client) return
  pendingSelfRememberInvalidations.set(client, (pendingSelfRememberInvalidations.get(client) || 0) + 1)
}

function decrementSelfRememberPending(client) {
  if (!client) return
  const cur = pendingSelfRememberInvalidations.get(client) || 0
  if (cur <= 1) pendingSelfRememberInvalidations.delete(client)
  else pendingSelfRememberInvalidations.set(client, cur - 1)
}

function ensureGuardInvalidationHook(cache) {
  const client = cache?.client
  if (!client || typeof client.onInvalidate !== 'function' || hookedClients.has(client)) return
  hookedClients.add(client)
  client.onInvalidate((payload) => {
    if (!payload) return
    const prefixes = Array.isArray(payload.prefixes) ? payload.prefixes : []
    const matchPrefix = prefixes.some((p) => p === GUARD_CACHE_PREFIX || GUARD_CACHE_PREFIX.startsWith(p))
    if (!matchPrefix) return
    // When this instance's own `remember()` incrementally updated its local snapshot
    // and broadcast `risk:guards:` for peers, skip wiping the fresh local snapshot.
    const isSelfOnlyGuardEvent =
      payload.origin === client.instanceId && prefixes.length === 1 && prefixes[0] === GUARD_CACHE_PREFIX
    if (isSelfOnlyGuardEvent && (pendingSelfRememberInvalidations.get(client) || 0) > 0) {
      decrementSelfRememberPending(client)
      return
    }
    invalidateRefusalGuardsSnapshot()
  })
}

export function invalidateRefusalGuardsSnapshot(db = null) {
  if (db) {
    dbSnapshots.delete(db)
  } else {
    dbSnapshots = new WeakMap()
  }
}

registerLocalCacheClearer(({ db = null, prefixes = null } = {}) => {
  if (Array.isArray(prefixes) && prefixes.length > 0) {
    const match = prefixes.some((p) => p === GUARD_CACHE_PREFIX || GUARD_CACHE_PREFIX.startsWith(p))
    if (!match) return
  }
  invalidateRefusalGuardsSnapshot(db)
})

function rowToRec(row) {
  if (!row) return null
  return {
    fingerprint: row.fingerprint,
    model: row.model,
    first_seen_at: row.first_seen_at,
    last_seen_at: row.last_seen_at,
    hit_count: Number(row.hit_count) || 0,
    source_request_id: row.source_request_id,
    error_message: row.error_message,
    preview: row.preview,
    expires_at: row.expires_at || null,
  }
}

export class RefusalGuardsRepo {
  constructor(db = getDb()) {
    this.db = db
    this._allActive = db.prepare(
      `SELECT fingerprint, model, first_seen_at, last_seen_at, hit_count,
              source_request_id, error_message, preview, expires_at, signature
       FROM refusal_guards
       WHERE expires_at IS NULL OR expires_at > ?`,
    )
    this._insert = db.prepare(`
      INSERT INTO refusal_guards (
        fingerprint, model, first_seen_at, last_seen_at, hit_count,
        source_request_id, error_message, preview, expires_at, signature
      ) VALUES (?, ?, ?, ?, 0, ?, ?, ?, ?, ?)
      ON CONFLICT(fingerprint) DO UPDATE SET
        last_seen_at = excluded.last_seen_at,
        error_message = COALESCE(excluded.error_message, refusal_guards.error_message),
        preview = COALESCE(excluded.preview, refusal_guards.preview),
        signature = COALESCE(excluded.signature, refusal_guards.signature),
        expires_at = CASE
          WHEN refusal_guards.expires_at IS NULL THEN NULL
          WHEN excluded.expires_at IS NULL THEN NULL
          ELSE excluded.expires_at
        END
    `)
    this._hit = db.prepare(`
      UPDATE refusal_guards SET hit_count = hit_count + 1, last_seen_at = ?
      WHERE fingerprint = ?
    `)
    this._list = db.prepare(
      `SELECT fingerprint, model, first_seen_at, last_seen_at, hit_count,
              source_request_id, error_message, preview, expires_at
       FROM refusal_guards
       WHERE expires_at IS NULL OR expires_at > ?
       ORDER BY last_seen_at DESC, fingerprint
       LIMIT ?`,
    )
    this._signatures = db.prepare(
      `SELECT fingerprint, signature FROM refusal_guards
       WHERE signature IS NOT NULL AND (expires_at IS NULL OR expires_at > ?)`,
    )
    this._count = db.prepare('SELECT COUNT(*) AS n FROM refusal_guards WHERE expires_at IS NULL OR expires_at > ?')
    this._pruneExpired = db.prepare(`
      DELETE FROM refusal_guards
      WHERE fingerprint IN (
        SELECT fingerprint FROM refusal_guards
        WHERE expires_at IS NOT NULL AND expires_at <= ?
        ORDER BY expires_at ASC
        LIMIT ?
      )
    `)
    this._remove = db.prepare('DELETE FROM refusal_guards WHERE fingerprint = ?')
    this._clear = db.prepare('DELETE FROM refusal_guards')
  }

  _resolvePgPool() {
    if (this.db?.pgPool && typeof this.db.pgPool.query === 'function') return this.db.pgPool
    if (this.db?.engine === 'postgres') {
      const pool = getPgPool()
      if (pool && typeof pool.query === 'function') return pool
    }
    return null
  }

  _invalidateSnapshot(broadcast = true) {
    dbSnapshots.delete(this.db)
    if (broadcast && isDbOpen() && this.db === getDb() && !hasAutomaticDbInvalidation(this.db)) {
      const client = getCacheRuntime()?.client
      client?.invalidate?.({ prefixes: [GUARD_CACHE_PREFIX] }).catch(() => {})
    }
  }

  _ensureSnapshot(now = Date.now()) {
    ensureGuardInvalidationHook(getCacheRuntime())
    const existing = dbSnapshots.get(this.db)
    if (existing && now - existing.loadedAt < SNAPSHOT_TTL_MS) {
      return existing
    }
    const rows = this._allActive.all(new Date(now).toISOString())
    const byFingerprint = new Map()
    const signatures = []
    for (const row of rows) {
      const rec = rowToRec(row)
      if (!rec) continue
      const expiresAtMs = rec.expires_at ? Date.parse(rec.expires_at) : null
      if (expiresAtMs != null && Number.isFinite(expiresAtMs) && expiresAtMs <= now) continue
      byFingerprint.set(rec.fingerprint, { rec, expiresAtMs })
      if (row.signature != null) {
        const decoded = decodeSignature(row.signature)
        if (decoded) {
          signatures.push({ fingerprint: rec.fingerprint, sig: decoded, expiresAtMs })
        }
      }
    }
    const snap = {
      revision: (existing?.revision || 0) + 1,
      loadedAt: now,
      byFingerprint,
      signatures,
    }
    dbSnapshots.set(this.db, snap)
    return snap
  }

  get(fingerprint) {
    const fp = String(fingerprint || '')
    if (!fp) return null
    const now = Date.now()
    const snap = this._ensureSnapshot(now)
    const entry = snap.byFingerprint.get(fp)
    if (!entry) return null
    if (entry.expiresAtMs != null && Number.isFinite(entry.expiresAtMs) && entry.expiresAtMs <= now) {
      this.remove(fp)
      return null
    }
    return { ...entry.rec }
  }

  remember({
    fingerprint,
    model = '',
    requestId = null,
    errorMessage = null,
    preview = null,
    expiresAt = null,
    signature = null,
  } = {}) {
    const fp = String(fingerprint || '').trim()
    if (!fp) return null
    const nowMs = Date.now()
    const now = new Date(nowMs).toISOString()
    const modelStr = String(model || '')
    const errMsg = errorMessage ? String(errorMessage).slice(0, 500) : null
    const previewStr = preview ? String(preview).slice(0, 240) : null
    const expStr = expiresAt || null
    const sigVal = signature || null

    const cache = getCacheRuntime()
    ensureGuardInvalidationHook(cache)
    const client = cache?.client || null
    const isPrimary = isDbOpen() && this.db === getDb()
    const autoPg = hasAutomaticDbInvalidation(this.db)
    const suppressAutoSelf = Boolean(autoPg && isPrimary && client && !this.db.isTransaction)

    if (suppressAutoSelf) incrementSelfRememberPending(client)
    let res
    try {
      res = this._insert.run(fp, modelStr, now, now, requestId, errMsg, previewStr, expStr, sigVal)
    } catch (err) {
      if (suppressAutoSelf) decrementSelfRememberPending(client)
      throw err
    }
    if (suppressAutoSelf && !(res?.changes > 0)) {
      decrementSelfRememberPending(client)
    }

    // Incrementally maintain any warm in-process snapshot instead of invalidating
    // and triggering immediate + delayed double full-table rescans.
    const snap = dbSnapshots.get(this.db)
    const prev = snap?.byFingerprint?.get(fp)?.rec || null
    const effectiveExpiresAt = prev ? (prev.expires_at === null || expStr === null ? null : expStr) : expStr
    const rec = {
      fingerprint: fp,
      model: prev ? prev.model : modelStr,
      first_seen_at: prev ? prev.first_seen_at : now,
      last_seen_at: now,
      hit_count: prev ? prev.hit_count : 0,
      source_request_id: prev ? prev.source_request_id : requestId,
      error_message: errMsg ?? prev?.error_message ?? null,
      preview: previewStr ?? prev?.preview ?? null,
      expires_at: effectiveExpiresAt,
    }
    const expiresAtMs = rec.expires_at ? Date.parse(rec.expires_at) : null
    const expired = expiresAtMs != null && Number.isFinite(expiresAtMs) && expiresAtMs <= nowMs

    if (snap) {
      if (expired) {
        snap.byFingerprint.delete(fp)
        const idx = snap.signatures.findIndex((item) => item.fingerprint === fp)
        if (idx !== -1) snap.signatures.splice(idx, 1)
      } else {
        snap.byFingerprint.set(fp, { rec, expiresAtMs })
        const existingSigIdx = snap.signatures.findIndex((item) => item.fingerprint === fp)
        if (sigVal != null) {
          const decoded = decodeSignature(sigVal)
          if (decoded) {
            const sigEntry = { fingerprint: fp, sig: decoded, expiresAtMs }
            if (existingSigIdx !== -1) snap.signatures[existingSigIdx] = sigEntry
            else snap.signatures.push(sigEntry)
          }
        } else if (existingSigIdx !== -1) {
          snap.signatures[existingSigIdx].expiresAtMs = expiresAtMs
        }
      }
    }

    // Broadcast to peer instances (SQLite / non-auto-PG mode) without wiping this instance's snapshot.
    if (!autoPg && isPrimary && client?.invalidate) {
      incrementSelfRememberPending(client)
      client.invalidate({ prefixes: [GUARD_CACHE_PREFIX] }).catch(() => {
        decrementSelfRememberPending(client)
      })
    }

    return expired ? null : { ...rec }
  }

  hit(fingerprint) {
    const fp = String(fingerprint || '').trim()
    if (!fp) return null
    const nowIsoStr = new Date().toISOString()
    this._hit.run(nowIsoStr, fp)
    const snap = dbSnapshots.get(this.db)
    const entry = snap?.byFingerprint?.get(fp)
    if (entry) {
      entry.rec.hit_count = (Number(entry.rec.hit_count) || 0) + 1
      entry.rec.last_seen_at = nowIsoStr
      return { ...entry.rec }
    }
    return this.get(fp)
  }

  /** Lightweight fire-and-forget hit counter (async PG pool when available, single UPDATE on SQLite). */
  recordHit(fingerprint) {
    const fp = String(fingerprint || '').trim()
    if (!fp) return
    const nowIso = new Date().toISOString()
    const snap = dbSnapshots.get(this.db)
    const entry = snap?.byFingerprint?.get(fp)
    if (entry) {
      entry.rec.hit_count = (Number(entry.rec.hit_count) || 0) + 1
      entry.rec.last_seen_at = nowIso
    }
    const pool = this._resolvePgPool()
    if (pool) {
      pool
        .query('UPDATE refusal_guards SET hit_count = hit_count + 1, last_seen_at = $1 WHERE fingerprint = $2', [
          nowIso,
          fp,
        ])
        .catch((err) => {
          console.warn('[refusal-guard] async hit update failed:', err?.message || err)
        })
      return
    }
    this._hit.run(nowIso, fp)
  }

  /** Highest stored user-text signature at or above the threshold (served from in-memory snapshot). */
  nearest(signature, threshold = REFUSAL_SIMILARITY) {
    const query = Array.isArray(signature) ? signature : decodeSignature(signature)
    if (!query) return null
    const now = Date.now()
    const snap = this._ensureSnapshot(now)
    let best = null
    for (const item of snap.signatures) {
      if (item.expiresAtMs != null && Number.isFinite(item.expiresAtMs) && item.expiresAtMs <= now) continue
      const score = signatureSimilarity(query, item.sig)
      if (score < threshold) continue
      if (!best || score > best.score) best = { fingerprint: item.fingerprint, score }
      if (score === 1) break
    }
    if (!best) return null
    const rec = this.get(best.fingerprint)
    if (!rec) return null
    return { ...rec, score: best.score }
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
        `SELECT fingerprint, model, first_seen_at, last_seen_at, hit_count,
                source_request_id, error_message, preview, expires_at
         FROM refusal_guards
         WHERE expires_at IS NULL OR expires_at > $1
         ORDER BY last_seen_at DESC, fingerprint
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
        'SELECT COUNT(*) AS n FROM refusal_guards WHERE expires_at IS NULL OR expires_at > $1',
        [cutoff],
      )
      return Number(res?.rows?.[0]?.n) || 0
    }
    return this.count(cutoff)
  }

  /** Bounded batch GC for expired refusal guards. */
  async pruneExpired(nowIso = new Date().toISOString(), limit = 500) {
    const n = Math.min(5000, Math.max(1, Math.floor(Number(limit) || 500)))
    const cutoff = normalizeNowIso(nowIso)
    const cutoffMs = Date.parse(cutoff)
    let deleted = 0
    const pool = this._resolvePgPool()
    if (pool) {
      const res = await pool.query(
        `DELETE FROM refusal_guards
         WHERE fingerprint IN (
           SELECT fingerprint FROM refusal_guards
           WHERE expires_at IS NOT NULL AND expires_at <= $1
           ORDER BY expires_at ASC
           LIMIT $2
         )`,
        [cutoff, n],
      )
      deleted = Number(res?.rowCount) || 0
    } else {
      deleted = Number(this._pruneExpired.run(cutoff, n)?.changes) || 0
    }
    if (deleted > 0 && Number.isFinite(cutoffMs)) {
      const snap = dbSnapshots.get(this.db)
      if (snap) {
        for (const [fp, entry] of snap.byFingerprint) {
          if (entry.expiresAtMs != null && Number.isFinite(entry.expiresAtMs) && entry.expiresAtMs <= cutoffMs) {
            snap.byFingerprint.delete(fp)
          }
        }
        snap.signatures = snap.signatures.filter(
          (item) => item.expiresAtMs == null || !Number.isFinite(item.expiresAtMs) || item.expiresAtMs > cutoffMs,
        )
      }
    }
    return deleted
  }

  remove(fingerprint) {
    const fp = String(fingerprint || '').trim()
    if (!fp) return false
    const removed = this._remove.run(fp).changes > 0
    if (removed) this._invalidateSnapshot(true)
    return removed
  }

  clear() {
    const changes = this._clear.run().changes
    this._invalidateSnapshot(true)
    return changes
  }
}
