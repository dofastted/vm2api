import { getDb, withTransaction } from '../database.mjs'
import { notifyPrimaryTablesMutated, resolveRepoPgPool, withPgTransaction } from '../pg/repo-helper.mjs'

const EP_COLS = [
  'id',
  'name',
  'disabled',
  'prefix',
  'base_url',
  'headers_json',
  'disable_cooling',
  'priority',
  'kind',
  'protocol',
  'risk_review_enabled',
  'body_policy',
  'owner_user_id',
  'created_at',
  'updated_at',
]
const KEY_COLS = ['id', 'endpoint_id', 'api_key', 'proxy_url', 'proxy_id', 'disabled', 'cooldown_until', 'created_at']
const MODEL_COLS = ['id', 'endpoint_id', 'sort', 'upstream_name', 'alias', 'image', 'thinking_levels_json']

function bool01(v) {
  return v ? 1 : 0
}

function rowEp(row) {
  if (!row) return null
  let headers = {}
  try {
    headers = row.headers_json ? JSON.parse(row.headers_json) : {}
  } catch {
    headers = {}
  }
  return {
    id: row.id,
    name: row.name,
    disabled: !!row.disabled,
    prefix: row.prefix || '',
    base_url: row.base_url,
    headers,
    disable_cooling: !!row.disable_cooling,
    priority: Number(row.priority) || 0,
    kind: row.kind || 'custom',
    protocol: row.protocol || 'anthropic',
    risk_review_enabled: !!row.risk_review_enabled,
    body_policy: row.body_policy === 'persona' ? 'persona' : 'caller',
    owner_user_id: row.owner_user_id ? String(row.owner_user_id).trim() || null : null,
    created_at: row.created_at,
    updated_at: row.updated_at,
  }
}

function rowKey(row) {
  if (!row) return null
  return {
    id: row.id,
    endpoint_id: row.endpoint_id,
    api_key: row.api_key,
    proxy_url: row.proxy_url || '',
    proxy_id: row.proxy_id || '',
    disabled: !!row.disabled,
    cooldown_until: row.cooldown_until || null,
    created_at: row.created_at,
  }
}

function rowModel(row) {
  if (!row) return null
  let thinking_levels = null
  try {
    thinking_levels = row.thinking_levels_json ? JSON.parse(row.thinking_levels_json) : null
  } catch {
    thinking_levels = null
  }
  return {
    id: row.id,
    endpoint_id: row.endpoint_id,
    sort: Number(row.sort) || 0,
    name: row.upstream_name,
    alias: row.alias,
    image: !!row.image,
    thinking: thinking_levels ? { levels: thinking_levels } : undefined,
  }
}

export class ApiEndpointsRepo {
  constructor(db = getDb(), { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool
    this._listEp = db.prepare('SELECT * FROM api_endpoints ORDER BY priority DESC, created_at, id')
    this._getEp = db.prepare('SELECT * FROM api_endpoints WHERE id = ?')
    this._insEp = db.prepare(
      `INSERT INTO api_endpoints (${EP_COLS.join(',')}) VALUES (${EP_COLS.map(() => '?').join(',')})`,
    )
    this._delEp = db.prepare('DELETE FROM api_endpoints WHERE id = ?')
    this._listKeys = db.prepare('SELECT * FROM api_endpoint_keys WHERE endpoint_id = ? ORDER BY created_at, id')
    this._listAllKeys = db.prepare('SELECT * FROM api_endpoint_keys ORDER BY created_at, id')
    this._getKey = db.prepare('SELECT * FROM api_endpoint_keys WHERE id = ?')
    this._insKey = db.prepare(
      `INSERT INTO api_endpoint_keys (${KEY_COLS.join(',')}) VALUES (${KEY_COLS.map(() => '?').join(',')})`,
    )
    this._delKey = db.prepare('DELETE FROM api_endpoint_keys WHERE id = ?')
    this._delKeysEp = db.prepare('DELETE FROM api_endpoint_keys WHERE endpoint_id = ?')
    this._listModels = db.prepare('SELECT * FROM api_endpoint_models WHERE endpoint_id = ? ORDER BY sort, id')
    this._listAllModels = db.prepare('SELECT * FROM api_endpoint_models ORDER BY sort, id')
    this._insModel = db.prepare(
      `INSERT INTO api_endpoint_models (${MODEL_COLS.join(',')}) VALUES (${MODEL_COLS.map(() => '?').join(',')})`,
    )
    this._delModelsEp = db.prepare('DELETE FROM api_endpoint_models WHERE endpoint_id = ?')
    this._cool = db.prepare('UPDATE api_endpoint_keys SET cooldown_until = ? WHERE id = ?')
    this._updKey = db.prepare(
      'UPDATE api_endpoint_keys SET api_key = ?, proxy_url = ?, proxy_id = ?, disabled = ?, cooldown_until = ? WHERE id = ?',
    )
  }

  listHydrated() {
    const endpoints = this._listEp.all()
    if (!endpoints.length) return []
    const keysByEp = new Map()
    for (const row of this._listAllKeys.all()) {
      const key = rowKey(row)
      let list = keysByEp.get(key.endpoint_id)
      if (!list) {
        list = []
        keysByEp.set(key.endpoint_id, list)
      }
      list.push(key)
    }
    const modelsByEp = new Map()
    for (const row of this._listAllModels.all()) {
      const model = rowModel(row)
      let list = modelsByEp.get(model.endpoint_id)
      if (!list) {
        list = []
        modelsByEp.set(model.endpoint_id, list)
      }
      list.push(model)
    }
    return endpoints.map((row) => {
      const ep = rowEp(row)
      return {
        ...ep,
        api_key_entries: keysByEp.get(ep.id) || [],
        models: modelsByEp.get(ep.id) || [],
      }
    })
  }

  getHydrated(id) {
    return this.hydrate(rowEp(this._getEp.get(id)))
  }

  hydrate(ep) {
    if (!ep) return null
    return {
      ...ep,
      api_key_entries: this._listKeys.all(ep.id).map(rowKey),
      models: this._listModels.all(ep.id).map(rowModel),
    }
  }

  _epValues(rec) {
    return {
      id: rec.id,
      name: rec.name,
      disabled: bool01(rec.disabled),
      prefix: rec.prefix || '',
      base_url: rec.base_url,
      headers_json: JSON.stringify(rec.headers || {}),
      disable_cooling: bool01(rec.disable_cooling),
      priority: Number(rec.priority) || 0,
      kind: rec.kind || 'custom',
      protocol: rec.protocol || 'anthropic',
      risk_review_enabled: bool01(rec.risk_review_enabled),
      body_policy: rec.body_policy === 'persona' ? 'persona' : 'caller',
      owner_user_id: rec.owner_user_id ? String(rec.owner_user_id).trim() || null : null,
      created_at: rec.created_at,
      updated_at: rec.updated_at,
    }
  }

  insertEndpoint(rec) {
    const vals = this._epValues(rec)
    this._insEp.run(...EP_COLS.map((c) => vals[c] ?? null))
    return this.getHydrated(rec.id)
  }

  updateEndpoint(rec) {
    const vals = this._epValues(rec)
    const cols = EP_COLS.filter((c) => c !== 'id')
    this.db
      .prepare(`UPDATE api_endpoints SET ${cols.map((c) => `${c} = ?`).join(', ')} WHERE id = ?`)
      .run(...cols.map((c) => vals[c] ?? null), rec.id)
    return this.getHydrated(rec.id)
  }

  createEndpointBundle(rec, models = [], keys = []) {
    withTransaction(this.db, () => {
      const vals = this._epValues(rec)
      this._insEp.run(...EP_COLS.map((c) => vals[c] ?? null))
      models.forEach((m, i) => {
        const levels = Array.isArray(m.thinking?.levels)
          ? m.thinking.levels
          : Array.isArray(m.thinking_levels)
            ? m.thinking_levels
            : null
        this._insModel.run(
          m.id,
          rec.id,
          Number(m.sort ?? i),
          m.name || m.upstream_name,
          m.alias || m.name,
          bool01(m.image),
          levels ? JSON.stringify(levels) : null,
        )
      })
      for (const k of keys) {
        this._insKey.run(
          k.id,
          rec.id,
          k.api_key,
          k.proxy_url || '',
          k.proxy_id || '',
          bool01(k.disabled),
          k.cooldown_until || null,
          k.created_at,
        )
      }
    })
    return this.getHydrated(rec.id)
  }

  updateEndpointBundle(rec, models = null) {
    withTransaction(this.db, () => {
      const vals = this._epValues(rec)
      const cols = EP_COLS.filter((c) => c !== 'id')
      this.db
        .prepare(`UPDATE api_endpoints SET ${cols.map((c) => `${c} = ?`).join(', ')} WHERE id = ?`)
        .run(...cols.map((c) => vals[c] ?? null), rec.id)
      if (Array.isArray(models)) {
        this._delModelsEp.run(rec.id)
        models.forEach((m, i) => {
          const levels = Array.isArray(m.thinking?.levels)
            ? m.thinking.levels
            : Array.isArray(m.thinking_levels)
              ? m.thinking_levels
              : null
          this._insModel.run(
            m.id,
            rec.id,
            Number(m.sort ?? i),
            m.name || m.upstream_name,
            m.alias || m.name,
            bool01(m.image),
            levels ? JSON.stringify(levels) : null,
          )
        })
      }
    })
    return this.getHydrated(rec.id)
  }

  removeEndpoint(id) {
    return withTransaction(this.db, () => {
      this._delKeysEp.run(id)
      this._delModelsEp.run(id)
      return this._delEp.run(id).changes > 0
    })
  }

  insertKey(rec) {
    this._insKey.run(
      rec.id,
      rec.endpoint_id,
      rec.api_key,
      rec.proxy_url || '',
      rec.proxy_id || '',
      bool01(rec.disabled),
      rec.cooldown_until || null,
      rec.created_at,
    )
    return rowKey(this._getKey.get(rec.id))
  }

  removeKey(id) {
    return this._delKey.run(id).changes > 0
  }

  updateKey(id, patch = {}) {
    const rec = rowKey(this._getKey.get(id))
    if (!rec) return null
    if (patch.api_key != null) {
      const next = String(patch.api_key).trim()
      if (next.length >= 4) rec.api_key = next
    }
    if (patch.proxy_url != null) rec.proxy_url = String(patch.proxy_url).trim()
    if (patch.proxy_id != null) rec.proxy_id = String(patch.proxy_id).trim()
    if (patch.disabled != null) rec.disabled = !!patch.disabled
    if (patch.cooldown_until !== undefined) rec.cooldown_until = patch.cooldown_until || null
    this._updKey.run(
      rec.api_key,
      rec.proxy_url || '',
      rec.proxy_id || '',
      bool01(rec.disabled),
      rec.cooldown_until,
      rec.id,
    )
    return rowKey(this._getKey.get(rec.id))
  }

  setKeyCooldown(id, untilIso) {
    this._cool.run(untilIso, id)
  }

  replaceModels(endpointId, models = []) {
    withTransaction(this.db, () => {
      this._delModelsEp.run(endpointId)
      models.forEach((m, i) => {
        const levels = Array.isArray(m.thinking?.levels)
          ? m.thinking.levels
          : Array.isArray(m.thinking_levels)
            ? m.thinking_levels
            : null
        this._insModel.run(
          m.id,
          endpointId,
          Number(m.sort ?? i),
          m.name || m.upstream_name,
          m.alias || m.name,
          bool01(m.image),
          levels ? JSON.stringify(levels) : null,
        )
      })
    })
    return this.getHydrated(endpointId)
  }

  _resolvePgPool() {
    return resolveRepoPgPool(this.db, this._pgPool)
  }

  async listHydratedAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.listHydrated()
    const [epRes, keyRes, modelRes] = await Promise.all([
      pgPool.query('SELECT * FROM api_endpoints ORDER BY priority DESC, created_at, id'),
      pgPool.query('SELECT * FROM api_endpoint_keys ORDER BY created_at, id'),
      pgPool.query('SELECT * FROM api_endpoint_models ORDER BY sort, id'),
    ])
    if (!epRes.rows.length) return []
    const keysByEp = new Map()
    for (const row of keyRes.rows) {
      const key = rowKey(row)
      let list = keysByEp.get(key.endpoint_id)
      if (!list) {
        list = []
        keysByEp.set(key.endpoint_id, list)
      }
      list.push(key)
    }
    const modelsByEp = new Map()
    for (const row of modelRes.rows) {
      const model = rowModel(row)
      let list = modelsByEp.get(model.endpoint_id)
      if (!list) {
        list = []
        modelsByEp.set(model.endpoint_id, list)
      }
      list.push(model)
    }
    return epRes.rows.map((row) => {
      const ep = rowEp(row)
      return {
        ...ep,
        api_key_entries: keysByEp.get(ep.id) || [],
        models: modelsByEp.get(ep.id) || [],
      }
    })
  }

  async hydrateAsync(ep) {
    if (!ep) return null
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.hydrate(ep)
    const [keyRes, modelRes] = await Promise.all([
      pgPool.query('SELECT * FROM api_endpoint_keys WHERE endpoint_id = $1 ORDER BY created_at, id', [ep.id]),
      pgPool.query('SELECT * FROM api_endpoint_models WHERE endpoint_id = $1 ORDER BY sort, id', [ep.id]),
    ])
    return {
      ...ep,
      api_key_entries: keyRes.rows.map(rowKey),
      models: modelRes.rows.map(rowModel),
    }
  }

  async getHydratedAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.getHydrated(id)
    const { rows } = await pgPool.query('SELECT * FROM api_endpoints WHERE id = $1', [id])
    return this.hydrateAsync(rowEp(rows[0]))
  }

  async insertEndpointAsync(rec) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.insertEndpoint(rec)
    const vals = this._epValues(rec)
    const placeholders = EP_COLS.map((_, i) => `$${i + 1}`).join(',')
    await pgPool.query(
      `INSERT INTO api_endpoints (${EP_COLS.join(',')}) VALUES (${placeholders})`,
      EP_COLS.map((c) => vals[c] ?? null),
    )
    notifyPrimaryTablesMutated(this.db, ['api_endpoints'])
    return this.getHydratedAsync(rec.id)
  }

  async updateEndpointAsync(rec) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.updateEndpoint(rec)
    const vals = this._epValues(rec)
    const cols = EP_COLS.filter((c) => c !== 'id')
    const sets = cols.map((c, i) => `${c} = $${i + 1}`).join(', ')
    await pgPool.query(`UPDATE api_endpoints SET ${sets} WHERE id = $${cols.length + 1}`, [
      ...cols.map((c) => vals[c] ?? null),
      rec.id,
    ])
    notifyPrimaryTablesMutated(this.db, ['api_endpoints'])
    return this.getHydratedAsync(rec.id)
  }

  async createEndpointBundleAsync(rec, models = [], keys = []) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.createEndpointBundle(rec, models, keys)
    const vals = this._epValues(rec)
    const placeholders = EP_COLS.map((_, i) => `$${i + 1}`).join(',')
    await withPgTransaction(pgPool, async (client) => {
      await client.query(
        `INSERT INTO api_endpoints (${EP_COLS.join(',')}) VALUES (${placeholders})`,
        EP_COLS.map((c) => vals[c] ?? null),
      )
      for (let i = 0; i < models.length; i++) {
        const m = models[i]
        const levels = Array.isArray(m.thinking?.levels)
          ? m.thinking.levels
          : Array.isArray(m.thinking_levels)
            ? m.thinking_levels
            : null
        await client.query(`INSERT INTO api_endpoint_models (${MODEL_COLS.join(',')}) VALUES ($1,$2,$3,$4,$5,$6,$7)`, [
          m.id,
          rec.id,
          Number(m.sort ?? i),
          m.name || m.upstream_name,
          m.alias || m.name,
          bool01(m.image),
          levels ? JSON.stringify(levels) : null,
        ])
      }
      for (const k of keys) {
        await client.query(`INSERT INTO api_endpoint_keys (${KEY_COLS.join(',')}) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)`, [
          k.id,
          rec.id,
          k.api_key,
          k.proxy_url || '',
          k.proxy_id || '',
          bool01(k.disabled),
          k.cooldown_until || null,
          k.created_at,
        ])
      }
    })
    const mutated = ['api_endpoints']
    if (models.length) mutated.push('api_endpoint_models')
    if (keys.length) mutated.push('api_endpoint_keys')
    notifyPrimaryTablesMutated(this.db, mutated)
    return this.getHydratedAsync(rec.id)
  }

  async updateEndpointBundleAsync(rec, models = null) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.updateEndpointBundle(rec, models)
    const vals = this._epValues(rec)
    const cols = EP_COLS.filter((c) => c !== 'id')
    const sets = cols.map((c, i) => `${c} = $${i + 1}`).join(', ')
    await withPgTransaction(pgPool, async (client) => {
      await client.query(`UPDATE api_endpoints SET ${sets} WHERE id = $${cols.length + 1}`, [
        ...cols.map((c) => vals[c] ?? null),
        rec.id,
      ])
      if (Array.isArray(models)) {
        await client.query('DELETE FROM api_endpoint_models WHERE endpoint_id = $1', [rec.id])
        for (let i = 0; i < models.length; i++) {
          const m = models[i]
          const levels = Array.isArray(m.thinking?.levels)
            ? m.thinking.levels
            : Array.isArray(m.thinking_levels)
              ? m.thinking_levels
              : null
          await client.query(
            `INSERT INTO api_endpoint_models (${MODEL_COLS.join(',')}) VALUES ($1,$2,$3,$4,$5,$6,$7)`,
            [
              m.id,
              rec.id,
              Number(m.sort ?? i),
              m.name || m.upstream_name,
              m.alias || m.name,
              bool01(m.image),
              levels ? JSON.stringify(levels) : null,
            ],
          )
        }
      }
    })
    notifyPrimaryTablesMutated(
      this.db,
      Array.isArray(models) ? ['api_endpoints', 'api_endpoint_models'] : ['api_endpoints'],
    )
    return this.getHydratedAsync(rec.id)
  }

  async removeEndpointAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.removeEndpoint(id)
    const removed = await withPgTransaction(pgPool, async (client) => {
      await client.query('DELETE FROM api_endpoint_keys WHERE endpoint_id = $1', [id])
      await client.query('DELETE FROM api_endpoint_models WHERE endpoint_id = $1', [id])
      const res = await client.query('DELETE FROM api_endpoints WHERE id = $1', [id])
      return (res.rowCount || 0) > 0
    })
    if (removed) {
      notifyPrimaryTablesMutated(this.db, ['api_endpoint_keys', 'api_endpoint_models', 'api_endpoints'])
    }
    return removed
  }

  async insertKeyAsync(rec) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.insertKey(rec)
    const { rows } = await pgPool.query(
      `INSERT INTO api_endpoint_keys (${KEY_COLS.join(',')}) VALUES ($1,$2,$3,$4,$5,$6,$7,$8) RETURNING *`,
      [
        rec.id,
        rec.endpoint_id,
        rec.api_key,
        rec.proxy_url || '',
        rec.proxy_id || '',
        bool01(rec.disabled),
        rec.cooldown_until || null,
        rec.created_at,
      ],
    )
    notifyPrimaryTablesMutated(this.db, ['api_endpoint_keys'])
    return rowKey(rows[0])
  }

  async removeKeyAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.removeKey(id)
    const res = await pgPool.query('DELETE FROM api_endpoint_keys WHERE id = $1', [id])
    const removed = (res.rowCount || 0) > 0
    if (removed) notifyPrimaryTablesMutated(this.db, ['api_endpoint_keys'])
    return removed
  }

  async updateKeyAsync(id, patch = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.updateKey(id, patch)
    const { rows: found } = await pgPool.query('SELECT * FROM api_endpoint_keys WHERE id = $1', [id])
    const rec = rowKey(found[0])
    if (!rec) return null
    if (patch.api_key != null) {
      const next = String(patch.api_key).trim()
      if (next.length >= 4) rec.api_key = next
    }
    if (patch.proxy_url != null) rec.proxy_url = String(patch.proxy_url).trim()
    if (patch.proxy_id != null) rec.proxy_id = String(patch.proxy_id).trim()
    if (patch.disabled != null) rec.disabled = !!patch.disabled
    if (patch.cooldown_until !== undefined) rec.cooldown_until = patch.cooldown_until || null
    const { rows } = await pgPool.query(
      'UPDATE api_endpoint_keys SET api_key = $1, proxy_url = $2, proxy_id = $3, disabled = $4, cooldown_until = $5 WHERE id = $6 RETURNING *',
      [rec.api_key, rec.proxy_url || '', rec.proxy_id || '', bool01(rec.disabled), rec.cooldown_until, rec.id],
    )
    notifyPrimaryTablesMutated(this.db, ['api_endpoint_keys'])
    return rowKey(rows[0])
  }

  async setKeyCooldownAsync(id, untilIso) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.setKeyCooldown(id, untilIso)
    await pgPool.query('UPDATE api_endpoint_keys SET cooldown_until = $1 WHERE id = $2', [untilIso, id])
    notifyPrimaryTablesMutated(this.db, ['api_endpoint_keys'])
  }

  async replaceModelsAsync(endpointId, models = []) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.replaceModels(endpointId, models)
    await withPgTransaction(pgPool, async (client) => {
      await client.query('DELETE FROM api_endpoint_models WHERE endpoint_id = $1', [endpointId])
      for (let i = 0; i < models.length; i++) {
        const m = models[i]
        const levels = Array.isArray(m.thinking?.levels)
          ? m.thinking.levels
          : Array.isArray(m.thinking_levels)
            ? m.thinking_levels
            : null
        await client.query(`INSERT INTO api_endpoint_models (${MODEL_COLS.join(',')}) VALUES ($1,$2,$3,$4,$5,$6,$7)`, [
          m.id,
          endpointId,
          Number(m.sort ?? i),
          m.name || m.upstream_name,
          m.alias || m.name,
          bool01(m.image),
          levels ? JSON.stringify(levels) : null,
        ])
      }
    })
    notifyPrimaryTablesMutated(this.db, ['api_endpoint_models'])
    return this.getHydratedAsync(endpointId)
  }
}
