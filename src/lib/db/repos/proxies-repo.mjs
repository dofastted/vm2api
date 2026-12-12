/**
 * proxies repository — SOCKS5 pool rows + pool config in settings.
 * The ProxyPool keeps its working set in memory (probe loop mutates it);
 * this repo is the persistence surface: loadAll / upsertManyAsync / deleteByIdsAsync / replaceAll.
 */

import { getDb, withTransaction } from '../database.mjs'
import { notifyPrimaryTablesMutated, resolveRepoPgPool, withPgTransaction } from '../pg/repo-helper.mjs'
import { SettingsRepo } from './settings-repo.mjs'

const CONFIG_KEY = 'proxy_pool_config'

const COLUMNS = [
  'id',
  'protocol',
  'host',
  'port',
  'username',
  'password',
  'raw',
  'status',
  'enabled',
  'name',
  'label',
  'owner_user_id',
  'bound_vm_id',
  'consecutive_failures',
  'latency_ms',
  'last_probe_at',
  'last_error',
  'geo_ip',
  'geo_country',
  'geo_country_code',
  'geo_region',
  'geo_city',
  'geo_isp',
  'geo_timezone',
  'geo_checked_at',
  'geo_error',
  'geo_v6_ip',
  'geo_v6_country',
  'geo_v6_country_code',
  'geo_v6_region',
  'geo_v6_city',
  'geo_v6_isp',
  'geo_v6_timezone',
  'geo_v6_checked_at',
  'geo_v6_error',
  'created_at',
  'updated_at',
  'domain_forward',
  'dns_disable_svcb_https',
  'retired_for',
]

const UPSERT_SET_CLAUSE = COLUMNS.filter((c) => c !== 'id')
  .map((c) => `${c} = EXCLUDED.${c}`)
  .join(', ')

function compareIdsAsc(a, b) {
  return a < b ? -1 : a > b ? 1 : 0
}

function normalizeUpsertRows(proxies) {
  const list = Array.isArray(proxies) ? proxies : []
  const byId = new Map()
  for (const p of list) {
    if (!p || p.id == null) continue
    const id = String(p.id).trim()
    if (!id) continue
    byId.set(id, p)
  }
  return Array.from(byId.keys())
    .sort(compareIdsAsc)
    .map((id) => byId.get(id))
}

function normalizeDeleteIds(ids) {
  const list = Array.isArray(ids) ? ids : []
  const unique = new Set()
  for (const raw of list) {
    if (raw == null) continue
    const id = String(raw).trim()
    if (id) unique.add(id)
  }
  return Array.from(unique).sort(compareIdsAsc)
}

function toNullableInt(v) {
  if (v == null || v === '' || typeof v === 'boolean') return null
  const n = Number(v)
  return Number.isFinite(n) ? Math.trunc(n) : null
}

function rowToProxy(row) {
  if (!row) return null
  // ProxyPool uses `scheme`; the stored column is `protocol`.
  return {
    ...row,
    port: toNullableInt(row.port),
    consecutive_failures: Math.max(0, toNullableInt(row.consecutive_failures) ?? 0),
    latency_ms: toNullableInt(row.latency_ms),
    scheme: row.protocol,
    enabled: !!row.enabled,
    domain_forward: !!row.domain_forward,
    dns_disable_svcb_https: !!row.dns_disable_svcb_https,
  }
}

export function proxyColumnValues(p) {
  return COLUMNS.map((c) => {
    if (c === 'id') return p.id == null ? null : String(p.id).trim() || null
    if (c === 'port' || c === 'latency_ms') return toNullableInt(p[c])
    if (c === 'consecutive_failures') return Math.max(0, toNullableInt(p.consecutive_failures) ?? 0)
    if (c === 'enabled') return p.enabled === false ? 0 : 1
    if (c === 'domain_forward') return p.domain_forward ? 1 : 0
    if (c === 'dns_disable_svcb_https') return p.dns_disable_svcb_https ? 1 : 0
    if (c === 'protocol') return p.scheme ?? p.protocol ?? 'socks5'
    if (c === 'name') {
      const port = toNullableInt(p.port)
      return p.name != null ? String(p.name) : p.host && port != null ? `${p.host}:${port}` : String(p.id ?? '').trim()
    }
    return p[c] ?? null
  })
}

const PG_INSERT_CHUNK_ROWS = 50
const PG_DELETE_CHUNK_IDS = 500

export class ProxiesRepo {
  constructor(db = getDb(), { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool || null
    this.settings = new SettingsRepo(db, { pgPool })
    this._all = db.prepare('SELECT * FROM proxies ORDER BY created_at, id')
    this._clear = db.prepare('DELETE FROM proxies')
    this._insert = db.prepare(`
      INSERT INTO proxies (${COLUMNS.join(', ')})
      VALUES (${COLUMNS.map(() => '?').join(', ')})
    `)
    this._upsert = db.prepare(`
      INSERT INTO proxies (${COLUMNS.join(', ')})
      VALUES (${COLUMNS.map(() => '?').join(', ')})
      ON CONFLICT (id) DO UPDATE SET ${UPSERT_SET_CLAUSE}
    `)
    this._deleteById = db.prepare('DELETE FROM proxies WHERE id = ?')
  }

  _resolvePgPool() {
    return resolveRepoPgPool(this.db, this._pgPool)
  }

  _notifyFallbackMutated() {
    if (this.db?.engine !== 'postgres') {
      notifyPrimaryTablesMutated(this.db, ['proxies'])
    }
  }

  loadAll() {
    return this._all.all().map(rowToProxy)
  }

  async loadAllAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.loadAll()
    const res = await pgPool.query('SELECT * FROM proxies ORDER BY created_at, id')
    return (res?.rows || []).map(rowToProxy)
  }

  async upsertManyAsync(proxies = []) {
    const sorted = normalizeUpsertRows(proxies)
    if (!sorted.length) return 0
    const pgPool = this._resolvePgPool()
    if (!pgPool) {
      withTransaction(this.db, () => {
        for (const p of sorted) {
          this._upsert.run(...proxyColumnValues(p))
        }
      })
      this._notifyFallbackMutated()
      return sorted.length
    }
    await withPgTransaction(pgPool, async (client) => {
      const colCount = COLUMNS.length
      for (let i = 0; i < sorted.length; i += PG_INSERT_CHUNK_ROWS) {
        const chunk = sorted.slice(i, i + PG_INSERT_CHUNK_ROWS)
        const params = []
        const tuples = []
        for (let rowIdx = 0; rowIdx < chunk.length; rowIdx += 1) {
          const vals = proxyColumnValues(chunk[rowIdx])
          const base = rowIdx * colCount
          tuples.push(`(${vals.map((_, cIdx) => `$${base + cIdx + 1}`).join(', ')})`)
          params.push(...vals)
        }
        await client.query(
          `INSERT INTO proxies (${COLUMNS.join(', ')}) VALUES ${tuples.join(', ')} ON CONFLICT (id) DO UPDATE SET ${UPSERT_SET_CLAUSE}`,
          params,
        )
      }
    })
    notifyPrimaryTablesMutated(this.db, ['proxies'])
    return sorted.length
  }

  async deleteByIdsAsync(ids = []) {
    const sorted = normalizeDeleteIds(ids)
    if (!sorted.length) return 0
    const pgPool = this._resolvePgPool()
    if (!pgPool) {
      withTransaction(this.db, () => {
        for (const id of sorted) {
          this._deleteById.run(id)
        }
      })
      this._notifyFallbackMutated()
      return sorted.length
    }
    await withPgTransaction(pgPool, async (client) => {
      for (let i = 0; i < sorted.length; i += PG_DELETE_CHUNK_IDS) {
        const chunk = sorted.slice(i, i + PG_DELETE_CHUNK_IDS)
        await client.query('DELETE FROM proxies WHERE id = ANY($1::text[])', [chunk])
      }
    })
    notifyPrimaryTablesMutated(this.db, ['proxies'])
    return sorted.length
  }

  replaceAll(proxies = []) {
    const sorted = normalizeUpsertRows(proxies)
    withTransaction(this.db, () => {
      this._clear.run()
      for (const p of sorted) {
        this._insert.run(...proxyColumnValues(p))
      }
    })
    this._notifyFallbackMutated()
  }

  async replaceAllAsync(proxies = []) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.replaceAll(proxies)
    const sorted = normalizeUpsertRows(proxies)
    await withPgTransaction(pgPool, async (client) => {
      await client.query('DELETE FROM proxies')
      const colCount = COLUMNS.length
      for (let i = 0; i < sorted.length; i += PG_INSERT_CHUNK_ROWS) {
        const chunk = sorted.slice(i, i + PG_INSERT_CHUNK_ROWS)
        const params = []
        const tuples = []
        for (let rowIdx = 0; rowIdx < chunk.length; rowIdx += 1) {
          const vals = proxyColumnValues(chunk[rowIdx])
          const base = rowIdx * colCount
          tuples.push(`(${vals.map((_, cIdx) => `$${base + cIdx + 1}`).join(', ')})`)
          params.push(...vals)
        }
        await client.query(`INSERT INTO proxies (${COLUMNS.join(', ')}) VALUES ${tuples.join(', ')}`, params)
      }
    })
    notifyPrimaryTablesMutated(this.db, ['proxies'])
  }

  getConfig(fallback = null) {
    return this.settings.get(CONFIG_KEY, fallback)
  }

  async getConfigAsync(fallback = null) {
    return this.settings.getAsync(CONFIG_KEY, fallback)
  }

  setConfig(config) {
    return this.settings.set(CONFIG_KEY, config)
  }

  async setConfigAsync(config) {
    return this.settings.setAsync(CONFIG_KEY, config)
  }
}
