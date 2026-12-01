/**
 * Indexed AFO usage aggregation over `usage_logs`.
 *
 * Designed specifically for large production SQLite/PostgreSQL databases (100 GB+):
 * EVERY query filters by explicit indexed keys (`vm_id = ? AND created_at >= ?` via
 * `idx_reqlog_vm`, or `api_key_id = ? AND created_at >= ?` via `idx_reqlog_key`) and
 * uses 100% SQLite + PostgreSQL compatible SQL (`COALESCE`, `SUBSTR`, no `IFNULL` or
 * `datetime()`).
 *
 * Splits usage cleanly into:
 *   - `billable`: real buyer/traffic consumption
 *   - `self_use`: supplier self-test keys (`afo_key_meta[key].exclude_from_consumption === true`)
 */

import { getDb, isDbOpen } from '../db/database.mjs'
import { normalizeOwnerId } from '../admin/resource-owner.mjs'

const MAX_HOURS = 720
const DEFAULT_HOURS = 24
const MAX_LOGS_LIMIT = 100
const DEFAULT_LOGS_LIMIT = 20

function clampInt(raw, min, max, fallback) {
  if (raw == null || raw === '') return fallback
  const n = Number(raw)
  if (!Number.isFinite(n)) return fallback
  return Math.min(max, Math.max(min, Math.trunc(n)))
}

function parseCsv(raw) {
  if (!raw) return []
  return [
    ...new Set(
      String(raw)
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean),
    ),
  ]
}

function emptyBucket() {
  return {
    requests: 0,
    success_requests: 0,
    error_requests: 0,
    input_tokens: 0,
    output_tokens: 0,
    cache_read_tokens: 0,
    cache_creation_tokens: 0,
    total_tokens: 0,
    cost_usd: 0,
    actual_cost_usd: 0,
    duration_ms_sum: 0,
    avg_duration_ms: 0,
    last_used_at: null,
  }
}

function mergeRowIntoBucket(bucket, row) {
  const reqs = Number(row.requests) || 0
  const errs = Number(row.error_requests) || 0
  const inp = Number(row.input_tokens) || 0
  const out = Number(row.output_tokens) || 0
  const cr = Number(row.cache_read_tokens) || 0
  const cc = Number(row.cache_creation_tokens) || 0
  const cost = Number(row.total_cost) || 0
  const actualCost = Number(row.actual_cost) || 0
  const durSum = Number(row.duration_ms_sum) || 0

  bucket.requests += reqs
  bucket.error_requests += errs
  bucket.success_requests += Math.max(0, reqs - errs)
  bucket.input_tokens += inp
  bucket.output_tokens += out
  bucket.cache_read_tokens += cr
  bucket.cache_creation_tokens += cc
  bucket.total_tokens =
    bucket.input_tokens + bucket.output_tokens + bucket.cache_read_tokens + bucket.cache_creation_tokens
  bucket.cost_usd = Math.round((bucket.cost_usd + cost) * 1e6) / 1e6
  bucket.actual_cost_usd = Math.round((bucket.actual_cost_usd + actualCost) * 1e6) / 1e6
  bucket.duration_ms_sum += durSum
  bucket.avg_duration_ms = bucket.requests > 0 ? Math.round(bucket.duration_ms_sum / bucket.requests) : 0
  if (row.last_used_at && (!bucket.last_used_at || String(row.last_used_at) > bucket.last_used_at)) {
    bucket.last_used_at = String(row.last_used_at)
  }
}

function finalizeBucket(bucket) {
  const out = { ...bucket }
  delete out.duration_ms_sum
  return out
}

function resolveSinceIso(query = {}) {
  const rawSince = typeof query.since === 'string' ? query.since.trim() : ''
  if (rawSince) {
    const parsed = Date.parse(rawSince)
    if (Number.isFinite(parsed)) {
      const minTs = Date.now() - MAX_HOURS * 3600_000
      return {
        sinceIso: new Date(Math.max(parsed, minTs)).toISOString(),
        hours: Math.max(1, Math.min(MAX_HOURS, Math.ceil((Date.now() - Math.max(parsed, minTs)) / 3600_000))),
      }
    }
  }
  const hours = clampInt(query.hours, 1, MAX_HOURS, DEFAULT_HOURS)
  return {
    sinceIso: new Date(Date.now() - hours * 3600_000).toISOString(),
    hours,
  }
}

/**
 * Query indexed usage metrics for AFO resources and keys.
 */
export function queryAfoUsage({
  db = null,
  supplierTagStore = null,
  afoKeyMetaStore = null,
  vms = [],
  geminiEnvs = [],
  apiEndpoints = [],
  query = {},
} = {}) {
  const conn = db || (isDbOpen() ? getDb() : null)
  const { sinceIso, hours } = resolveSinceIso(query)
  const bucketKind =
    String(query.bucket || '')
      .trim()
      .toLowerCase() === 'day' || hours > 72
      ? 'day'
      : 'hour'
  const bucketPrefixLen = bucketKind === 'day' ? 10 : 13
  const filterOwner = normalizeOwnerId(query.owner_user_id)
  const filterSupplier = normalizeOwnerId(query.supplier_id)
  const filterAfoUser = normalizeOwnerId(query.afo_user_id)
  const filterVmIds = parseCsv(query.vm_id || query.resource_id)
  const filterKeyIds = parseCsv(query.api_key_id)
  const includeLogs =
    String(query.include_logs || '').trim() === '1' || String(query.include_logs || '').trim() === 'true'
  const logsLimit = clampInt(query.limit, 1, MAX_LOGS_LIMIT, DEFAULT_LOGS_LIMIT)

  const keyMetaMap = afoKeyMetaStore?.getAllMap?.({ includeArchived: true }) || new Map()
  const selfUseKeyIds = new Set()
  for (const [keyId, meta] of keyMetaMap.entries()) {
    if (meta?.exclude_from_consumption) selfUseKeyIds.add(keyId)
  }

  // Build authoritative AFO resource map (VMs + Gemini envs + Endpoints)
  const vmTags = supplierTagStore?.mapFor?.('vm') || new Map()
  const geminiTags = supplierTagStore?.mapFor?.('gemini') || new Map()
  const endpointTags = supplierTagStore?.mapFor?.('endpoint') || new Map()

  const resourceInfo = new Map()
  for (const vm of vms || []) {
    if (!vm?.id) continue
    const tag = vmTags.get(vm.id) || null
    const owner = normalizeOwnerId(vm.owner_user_id)
    const supplierId = tag?.supplier_id || owner
    if (!tag && !owner) continue
    if (tag && tag.external_source !== 'afo' && !filterVmIds.includes(vm.id)) continue
    if (!tag && !filterVmIds.includes(vm.id) && (!filterOwner || owner !== filterOwner)) continue
    resourceInfo.set(vm.id, {
      resource_id: vm.id,
      kind: 'vm',
      name: vm.name || vm.id,
      owner_user_id: owner,
      supplier_id: supplierId,
      supplier_name: tag?.supplier_name || null,
    })
  }
  for (const env of geminiEnvs || []) {
    const id = String(env?.id ?? env?.env_id ?? '').trim()
    if (!id) continue
    const tag = geminiTags.get(id) || null
    const owner = normalizeOwnerId(env.owner_user_id)
    const supplierId = tag?.supplier_id || owner
    if (!tag && !owner) continue
    if (tag && tag.external_source !== 'afo' && !filterVmIds.includes(id)) continue
    if (!tag && !filterVmIds.includes(id) && (!filterOwner || owner !== filterOwner)) continue
    resourceInfo.set(id, {
      resource_id: id,
      kind: 'gemini',
      name: env.name || id,
      owner_user_id: owner,
      supplier_id: supplierId,
      supplier_name: tag?.supplier_name || null,
    })
  }
  for (const ep of apiEndpoints || []) {
    if (!ep?.id) continue
    const tag = endpointTags.get(ep.id) || null
    const owner = normalizeOwnerId(ep.owner_user_id)
    const supplierId = tag?.supplier_id || owner
    if (!tag && !owner) continue
    if (tag && tag.external_source !== 'afo' && !filterVmIds.includes(ep.id)) continue
    if (!tag && !filterVmIds.includes(ep.id) && (!filterOwner || owner !== filterOwner)) continue
    resourceInfo.set(ep.id, {
      resource_id: ep.id,
      kind: 'endpoint',
      name: ep.name || ep.id,
      owner_user_id: owner,
      supplier_id: supplierId,
      supplier_name: tag?.supplier_name || null,
    })
  }

  // Apply explicit resource filters
  const hasResourceFilter = Boolean(filterVmIds.length > 0 || filterOwner || filterSupplier)
  const hasKeyFilter = Boolean(filterKeyIds.length > 0 || filterAfoUser)
  let targetResourceIds = []
  if (filterVmIds.length > 0) {
    targetResourceIds = filterVmIds
  } else if (!hasKeyFilter || filterOwner || filterSupplier) {
    for (const [rid, info] of resourceInfo.entries()) {
      if (filterOwner && info.owner_user_id !== filterOwner) continue
      if (filterSupplier && info.supplier_id !== filterSupplier) continue
      targetResourceIds.push(rid)
    }
  }

  // Resolve target API key IDs (strictly scoped so owner/supplier queries never leak foreign keys)
  let targetKeyIds = []
  if (filterKeyIds.length > 0) {
    targetKeyIds = filterKeyIds
  } else if (filterAfoUser) {
    for (const [keyId, meta] of keyMetaMap.entries()) {
      if (meta.afo_user_id === filterAfoUser) targetKeyIds.push(keyId)
    }
  } else if (filterOwner || filterSupplier) {
    const scopeUid = filterOwner || filterSupplier
    for (const [keyId, meta] of keyMetaMap.entries()) {
      if (meta.afo_user_id === scopeUid) targetKeyIds.push(keyId)
    }
  } else if (filterVmIds.length > 0) {
    const allowedOwners = new Set()
    for (const rid of filterVmIds) {
      const info = resourceInfo.get(rid)
      if (info?.owner_user_id) allowedOwners.add(info.owner_user_id)
      if (info?.supplier_id) allowedOwners.add(info.supplier_id)
    }
    if (allowedOwners.size > 0) {
      for (const [keyId, meta] of keyMetaMap.entries()) {
        if (meta.afo_user_id && allowedOwners.has(meta.afo_user_id)) targetKeyIds.push(keyId)
      }
    }
  } else {
    targetKeyIds = [...keyMetaMap.keys()]
  }
  const targetKeySet = new Set(targetKeyIds)

  const dbVmIdsForResource = (rid) => {
    const info = resourceInfo.get(rid)
    if (info?.kind === 'gemini' && !rid.startsWith('gemini:')) {
      return [rid, `gemini:${rid}`]
    }
    return [rid]
  }
  const targetDbVmIdSet = new Set()
  for (const rid of targetResourceIds) {
    for (const dbId of dbVmIdsForResource(rid)) targetDbVmIdSet.add(dbId)
  }

  const summary = {
    billable: emptyBucket(),
    self_use: emptyBucket(),
    total: emptyBucket(),
  }
  const byResourceMap = new Map()
  const bySupplierMap = new Map()
  const byKeyMap = new Map()
  const seriesMap = new Map()
  let recentLogs = []

  if (!conn) {
    return {
      window_hours: hours,
      since: sinceIso,
      bucket: bucketKind,
      summary: {
        billable: finalizeBucket(summary.billable),
        self_use: finalizeBucket(summary.self_use),
        total: finalizeBucket(summary.total),
      },
      by_resource: [],
      by_supplier: [],
      by_key: [],
      series: [],
      recent_logs: [],
    }
  }

  const ensureResourceAgg = (rid) => {
    let entry = byResourceMap.get(rid)
    if (!entry) {
      const info = resourceInfo.get(rid) || {
        resource_id: rid,
        kind: 'vm',
        name: rid,
        owner_user_id: null,
        supplier_id: null,
        supplier_name: null,
      }
      entry = {
        ...info,
        billable: emptyBucket(),
        self_use: emptyBucket(),
        total: emptyBucket(),
      }
      byResourceMap.set(rid, entry)
    }
    return entry
  }

  const ensureSupplierAgg = (supplierId, supplierName = null) => {
    if (!supplierId) return null
    let entry = bySupplierMap.get(supplierId)
    if (!entry) {
      entry = {
        supplier_id: supplierId,
        supplier_name: supplierName || null,
        billable: emptyBucket(),
        self_use: emptyBucket(),
        total: emptyBucket(),
      }
      bySupplierMap.set(supplierId, entry)
    } else if (!entry.supplier_name && supplierName) {
      entry.supplier_name = supplierName
    }
    return entry
  }

  const ensureSeriesPoint = (tsPrefix) => {
    const isoKey = bucketKind === 'day' ? `${tsPrefix}T00:00:00Z` : `${tsPrefix}:00:00Z`
    let entry = seriesMap.get(isoKey)
    if (!entry) {
      entry = {
        ts: isoKey,
        billable_requests: 0,
        self_use_requests: 0,
        error_requests: 0,
        billable_error_requests: 0,
        self_use_error_requests: 0,
        billable_tokens: 0,
        self_use_tokens: 0,
        billable_cost_usd: 0,
        self_use_cost_usd: 0,
      }
      seriesMap.set(isoKey, entry)
    }
    return entry
  }

  const ensureKeyAgg = (keyId) => {
    let entry = byKeyMap.get(keyId)
    if (!entry) {
      const meta = keyMetaMap.get(keyId) || null
      const isSelfUse = Boolean(meta?.exclude_from_consumption)
      entry = {
        api_key_id: keyId,
        afo_user_id: meta?.afo_user_id ?? null,
        afo_key_role: meta?.role ?? null,
        exclude_from_consumption: isSelfUse,
        ...emptyBucket(),
      }
      byKeyMap.set(keyId, entry)
    }
    return entry
  }

  // 1. Per-resource indexed aggregation (`idx_reqlog_vm`: vm_id = ? AND created_at >= ?)
  if (targetResourceIds.length > 0) {
    const stmtByVm = conn.prepare(`
      SELECT
        COALESCE(api_key_id, '') AS api_key_id,
        SUBSTR(created_at, 1, ${bucketPrefixLen}) AS bucket_ts,
        COUNT(*) AS requests,
        SUM(CASE WHEN status >= 400 OR status = 0 THEN 1 ELSE 0 END) AS error_requests,
        SUM(COALESCE(input_tokens, 0)) AS input_tokens,
        SUM(COALESCE(output_tokens, 0)) AS output_tokens,
        SUM(COALESCE(cache_read_tokens, 0)) AS cache_read_tokens,
        SUM(COALESCE(cache_creation_tokens, 0)) AS cache_creation_tokens,
        SUM(COALESCE(total_cost, 0)) AS total_cost,
        SUM(COALESCE(actual_cost, 0)) AS actual_cost,
        SUM(COALESCE(duration_ms, 0)) AS duration_ms_sum,
        MAX(created_at) AS last_used_at
      FROM usage_logs
      WHERE vm_id = ? AND created_at >= ?
      GROUP BY COALESCE(api_key_id, ''), SUBSTR(created_at, 1, ${bucketPrefixLen})
    `)

    for (const rid of targetResourceIds) {
      const resAgg = ensureResourceAgg(rid)
      const supAgg = ensureSupplierAgg(resAgg.supplier_id, resAgg.supplier_name)
      for (const dbVmId of dbVmIdsForResource(rid)) {
        const rows = stmtByVm.all(dbVmId, sinceIso)
        for (const row of rows) {
          const keyId = String(row.api_key_id || '')
          if (hasKeyFilter && !targetKeySet.has(keyId)) continue
          const isSelfUse = keyId ? selfUseKeyIds.has(keyId) : false
          const targetKind = isSelfUse ? 'self_use' : 'billable'

          mergeRowIntoBucket(summary[targetKind], row)
          mergeRowIntoBucket(summary.total, row)
          mergeRowIntoBucket(resAgg[targetKind], row)
          mergeRowIntoBucket(resAgg.total, row)
          if (supAgg) {
            mergeRowIntoBucket(supAgg[targetKind], row)
            mergeRowIntoBucket(supAgg.total, row)
          }
          if (hasResourceFilter && hasKeyFilter && keyId) {
            mergeRowIntoBucket(ensureKeyAgg(keyId), row)
          }

          if (row.bucket_ts) {
            const sp = ensureSeriesPoint(String(row.bucket_ts))
            const reqs = Number(row.requests) || 0
            const errs = Number(row.error_requests) || 0
            const toks =
              (Number(row.input_tokens) || 0) +
              (Number(row.output_tokens) || 0) +
              (Number(row.cache_read_tokens) || 0) +
              (Number(row.cache_creation_tokens) || 0)
            const cost = Number(row.total_cost) || 0
            sp.error_requests += errs
            if (isSelfUse) {
              sp.self_use_requests += reqs
              sp.self_use_error_requests += errs
              sp.self_use_tokens += toks
              sp.self_use_cost_usd = Math.round((sp.self_use_cost_usd + cost) * 1e6) / 1e6
            } else {
              sp.billable_requests += reqs
              sp.billable_error_requests += errs
              sp.billable_tokens += toks
              sp.billable_cost_usd = Math.round((sp.billable_cost_usd + cost) * 1e6) / 1e6
            }
          }
        }
      }
    }
  }

  // 2. Per-key indexed aggregation (`idx_reqlog_key`: api_key_id = ? AND created_at >= ?)
  const keySeriesNeeded = !hasResourceFilter && targetResourceIds.length === 0 && targetKeyIds.length > 0
  if (targetKeyIds.length > 0 && !(hasResourceFilter && hasKeyFilter)) {
    const stmtByKey = conn.prepare(`
      SELECT
        SUBSTR(created_at, 1, ${bucketPrefixLen}) AS bucket_ts,
        COUNT(*) AS requests,
        SUM(CASE WHEN status >= 400 OR status = 0 THEN 1 ELSE 0 END) AS error_requests,
        SUM(COALESCE(input_tokens, 0)) AS input_tokens,
        SUM(COALESCE(output_tokens, 0)) AS output_tokens,
        SUM(COALESCE(cache_read_tokens, 0)) AS cache_read_tokens,
        SUM(COALESCE(cache_creation_tokens, 0)) AS cache_creation_tokens,
        SUM(COALESCE(total_cost, 0)) AS total_cost,
        SUM(COALESCE(actual_cost, 0)) AS actual_cost,
        SUM(COALESCE(duration_ms, 0)) AS duration_ms_sum,
        MAX(created_at) AS last_used_at
      FROM usage_logs
      WHERE api_key_id = ? AND created_at >= ?
      GROUP BY SUBSTR(created_at, 1, ${bucketPrefixLen})
    `)

    for (const keyId of targetKeyIds) {
      const meta = keyMetaMap.get(keyId) || null
      const isSelfUse = Boolean(meta?.exclude_from_consumption)
      const entry = ensureKeyAgg(keyId)
      const rows = stmtByKey.all(keyId, sinceIso)
      for (const row of rows) {
        mergeRowIntoBucket(entry, row)
        if (keySeriesNeeded) {
          const targetKind = isSelfUse ? 'self_use' : 'billable'
          mergeRowIntoBucket(summary[targetKind], row)
          mergeRowIntoBucket(summary.total, row)
          if (row.bucket_ts) {
            const sp = ensureSeriesPoint(String(row.bucket_ts))
            const reqs = Number(row.requests) || 0
            const errs = Number(row.error_requests) || 0
            const toks =
              (Number(row.input_tokens) || 0) +
              (Number(row.output_tokens) || 0) +
              (Number(row.cache_read_tokens) || 0) +
              (Number(row.cache_creation_tokens) || 0)
            const cost = Number(row.total_cost) || 0
            sp.error_requests += errs
            if (isSelfUse) {
              sp.self_use_requests += reqs
              sp.self_use_error_requests += errs
              sp.self_use_tokens += toks
              sp.self_use_cost_usd = Math.round((sp.self_use_cost_usd + cost) * 1e6) / 1e6
            } else {
              sp.billable_requests += reqs
              sp.billable_error_requests += errs
              sp.billable_tokens += toks
              sp.billable_cost_usd = Math.round((sp.billable_cost_usd + cost) * 1e6) / 1e6
            }
          }
        }
      }
    }
  }

  // 3. Optional recent sanitized logs (strictly indexed per VM or per key, merged in JS)
  if (includeLogs) {
    const collected = new Map()
    if (targetResourceIds.length > 0 && !hasKeyFilter) {
      const stmtLogsVm = conn.prepare(`
        SELECT
          request_id, created_at, vm_id, api_key_id, vm_owner_user_id,
          model, protocol, status, duration_ms,
          COALESCE(input_tokens, 0) AS input_tokens,
          COALESCE(output_tokens, 0) AS output_tokens,
          COALESCE(cache_read_tokens, 0) AS cache_read_tokens,
          COALESCE(cache_creation_tokens, 0) AS cache_creation_tokens,
          COALESCE(total_cost, 0) AS total_cost,
          COALESCE(actual_cost, 0) AS actual_cost,
          error_code
        FROM usage_logs
        WHERE vm_id = ? AND created_at >= ?
        ORDER BY created_at DESC
        LIMIT ?
      `)
      for (const rid of targetResourceIds) {
        for (const dbVmId of dbVmIdsForResource(rid)) {
          for (const r of stmtLogsVm.all(dbVmId, sinceIso, logsLimit)) {
            collected.set(r.request_id || `${r.created_at}:${r.vm_id}:${r.api_key_id}`, r)
          }
        }
      }
    } else if (targetKeyIds.length > 0 && (!hasResourceFilter || targetResourceIds.length > 0)) {
      const stmtLogsKey = conn.prepare(`
        SELECT
          request_id, created_at, vm_id, api_key_id, vm_owner_user_id,
          model, protocol, status, duration_ms,
          COALESCE(input_tokens, 0) AS input_tokens,
          COALESCE(output_tokens, 0) AS output_tokens,
          COALESCE(cache_read_tokens, 0) AS cache_read_tokens,
          COALESCE(cache_creation_tokens, 0) AS cache_creation_tokens,
          COALESCE(total_cost, 0) AS total_cost,
          COALESCE(actual_cost, 0) AS actual_cost,
          error_code
        FROM usage_logs
        WHERE api_key_id = ? AND created_at >= ?
        ORDER BY created_at DESC
        LIMIT ?
      `)
      const fetchLimit = hasResourceFilter ? Math.min(500, logsLimit * 5) : logsLimit
      for (const keyId of targetKeyIds) {
        for (const r of stmtLogsKey.all(keyId, sinceIso, fetchLimit)) {
          if (hasResourceFilter && !targetDbVmIdSet.has(String(r.vm_id || ''))) continue
          collected.set(r.request_id || `${r.created_at}:${r.vm_id}:${r.api_key_id}`, r)
        }
      }
    }

    recentLogs = [...collected.values()]
      .sort((a, b) => String(b.created_at || '').localeCompare(String(a.created_at || '')))
      .slice(0, logsLimit)
      .map((r) => {
        const meta = r.api_key_id ? keyMetaMap.get(r.api_key_id) || null : null
        const rawVmId = r.vm_id ? String(r.vm_id) : null
        const normVmId = rawVmId ? rawVmId.replace(/^gemini:/, '') : null
        const info = (rawVmId && resourceInfo.get(rawVmId)) || (normVmId && resourceInfo.get(normVmId)) || null
        return {
          request_id: r.request_id || null,
          created_at: r.created_at || null,
          vm_id: info?.resource_id || rawVmId,
          resource_kind: info?.kind || (rawVmId?.startsWith('gemini:') ? 'gemini' : 'vm'),
          supplier_id: info?.supplier_id || r.vm_owner_user_id || null,
          supplier_name: info?.supplier_name || null,
          api_key_id: r.api_key_id || null,
          afo_user_id: meta?.afo_user_id ?? null,
          afo_key_role: meta?.role ?? null,
          is_self_use: Boolean(meta?.exclude_from_consumption),
          model: r.model || null,
          protocol: r.protocol || null,
          status: Number(r.status) || 0,
          duration_ms: Number(r.duration_ms) || 0,
          input_tokens: Number(r.input_tokens) || 0,
          output_tokens: Number(r.output_tokens) || 0,
          cache_read_tokens: Number(r.cache_read_tokens) || 0,
          cache_creation_tokens: Number(r.cache_creation_tokens) || 0,
          total_tokens:
            (Number(r.input_tokens) || 0) +
            (Number(r.output_tokens) || 0) +
            (Number(r.cache_read_tokens) || 0) +
            (Number(r.cache_creation_tokens) || 0),
          cost_usd: Math.round((Number(r.total_cost) || 0) * 1e6) / 1e6,
          actual_cost_usd: Math.round((Number(r.actual_cost) || 0) * 1e6) / 1e6,
          error_code: r.error_code || null,
        }
      })
  }

  return {
    window_hours: hours,
    since: sinceIso,
    bucket: bucketKind,
    summary: {
      billable: finalizeBucket(summary.billable),
      self_use: finalizeBucket(summary.self_use),
      total: finalizeBucket(summary.total),
    },
    by_resource: [...byResourceMap.values()].map((entry) => ({
      resource_id: entry.resource_id,
      kind: entry.kind,
      name: entry.name,
      owner_user_id: entry.owner_user_id,
      supplier_id: entry.supplier_id,
      supplier_name: entry.supplier_name,
      billable: finalizeBucket(entry.billable),
      self_use: finalizeBucket(entry.self_use),
      total: finalizeBucket(entry.total),
    })),
    by_supplier: [...bySupplierMap.values()].map((entry) => ({
      supplier_id: entry.supplier_id,
      supplier_name: entry.supplier_name,
      billable: finalizeBucket(entry.billable),
      self_use: finalizeBucket(entry.self_use),
      total: finalizeBucket(entry.total),
    })),
    by_key: [...byKeyMap.values()].map((entry) => finalizeBucket(entry)),
    series: [...seriesMap.values()].sort((a, b) => a.ts.localeCompare(b.ts)),
    recent_logs: recentLogs,
  }
}
