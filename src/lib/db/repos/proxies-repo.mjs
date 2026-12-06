/**
 * proxies repository — SOCKS5 pool rows + pool config in settings.
 * The ProxyPool keeps its working set in memory (probe loop mutates it);
 * this repo is the persistence surface: loadAll / replaceAll.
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
]

function rowToProxy(row) {
  if (!row) return null
  // ProxyPool uses `scheme`; the stored column is `protocol`.
  return {
    ...row,
    scheme: row.protocol,
    enabled: !!row.enabled,
    domain_forward: !!row.domain_forward,
    dns_disable_svcb_https: !!row.dns_disable_svcb_https,
  }
}

function proxyColumnValues(p) {
  return COLUMNS.map((c) => {
    if (c === 'enabled') return p.enabled === false ? 0 : 1
    if (c === 'domain_forward') return p.domain_forward ? 1 : 0
    if (c === 'dns_disable_svcb_https') return p.dns_disable_svcb_https ? 1 : 0
    if (c === 'protocol') return p.scheme ?? p.protocol ?? 'socks5'
    if (c === 'name') return p.name ?? (p.host && p.port != null ? `${p.host}:${p.port}` : p.id)
    return p[c] ?? null
  })
}

const PG_INSERT_CHUNK_ROWS = 50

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
  }

  _resolvePgPool() {
    return resolveRepoPgPool(this.db, this._pgPool)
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

  replaceAll(proxies = []) {
    withTransaction(this.db, () => {
      this._clear.run()
      for (const p of proxies) {
        this._insert.run(...proxyColumnValues(p))
      }
    })
  }

  async replaceAllAsync(proxies = []) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.replaceAll(proxies)
    const list = Array.isArray(proxies) ? proxies : []
    await withPgTransaction(pgPool, async (client) => {
      await client.query('DELETE FROM proxies')
      const colCount = COLUMNS.length
      for (let i = 0; i < list.length; i += PG_INSERT_CHUNK_ROWS) {
        const chunk = list.slice(i, i + PG_INSERT_CHUNK_ROWS)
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
