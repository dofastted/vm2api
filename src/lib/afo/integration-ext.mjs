/**
 * Modular AFO runway extensions for `/api/integration/v1/*` and `/api/panel/*`.
 *
 * Isolates AFO-specific route matching, payload sanitization, backend-mode endpoints,
 * supplier catalog/tagging routes, and VM restart orchestration so core files only
 * require minimal, low-conflict hooks.
 */

import path from 'node:path'
import { attachSupplierFields, parseSupplierTagInput } from './supplier-tags.mjs'
import { queryAfoUsage } from './usage-query.mjs'
import { canBindProxyToVm, normalizeOwnerId, assignOriginForOwner, VM_ORIGIN } from '../admin/resource-owner.mjs'
import { isValidVmId, withVmLock } from '../vm/vm-file.mjs'
import { getVm, listVms, patchVmRecord, persistVmOwner, summarizeVm } from '../vm/vm-registry.mjs'
import { applyScheduleOff, migrateScheduleRecord } from '../pool/schedule-state.mjs'
import { stopSlot } from '../vm/slot-runtime.mjs'
import { powerOnSlot } from '../vm/slot-recovery.mjs'
import { releaseKernelInstallSafetyHold } from '../vm/kernel-install.mjs'

const ID_PART = '([^/]+)'

/**
 * Extra whitelisted fields permitted on `POST /api/integration/v1/vms`.
 * Intentionally excludes internal cluster placement fields like `node_id`.
 */
export const AFO_VM_CREATE_EXTRA_FIELDS = Object.freeze([
  'auto_allocate_proxy',
  'auto_start',
  'note',
  'weight',
  'rpm_limit',
  'supplier',
  'supplier_id',
  'supplier_name',
  'supplier_email',
  'supplier_tier',
  'external_source',
])

const VM_PATCH_ALLOWED = Object.freeze([
  'name',
  'note',
  'schedulable',
  'max_concurrency',
  'max_rpm',
  'rpm_limit',
  'max_sessions',
  'weight',
  'schedule_level',
  'allowed_models',
  'proxy_id',
  'owner_user_id',
  'supplier',
  'supplier_id',
  'supplier_name',
  'supplier_email',
  'supplier_tier',
  'external_source',
])

const SUPPLIER_PATCH_ALLOWED = Object.freeze([
  'supplier',
  'supplier_id',
  'supplier_name',
  'supplier_email',
  'supplier_tier',
  'external_source',
  'owner_user_id',
  'user_id',
])

const GEMINI_PATCH_ALLOWED = Object.freeze([
  'name',
  'schedulable',
  'schedule_level',
  'max_concurrency',
  'proxy_id',
  'telemetry_enabled',
  'egress_ip',
  'request_ip_address',
  'geo',
  'owner_user_id',
  'user_id',
  'supplier',
  'supplier_id',
  'supplier_name',
  'supplier_email',
  'supplier_tier',
  'external_source',
])

function pickAllowed(body = {}, allowed = []) {
  const out = {}
  if (!body || typeof body !== 'object' || Array.isArray(body)) return out
  for (const key of allowed) {
    if (Object.hasOwn(body, key)) out[key] = body[key]
  }
  return out
}

export function sanitizeVmPatchBody(body = {}) {
  return pickAllowed(body, VM_PATCH_ALLOWED)
}

export function sanitizeSupplierPatchBody(body = {}) {
  return pickAllowed(body, SUPPLIER_PATCH_ALLOWED)
}

export function sanitizeGeminiPatchBody(body = {}) {
  return pickAllowed(body, GEMINI_PATCH_ALLOWED)
}

const CREDENTIAL_FAILURE_RE =
  /oauth_revoked|oauth_invalid_grant|invalid_grant|refresh_token_missing|token has been revoked|token_revoked|invalidated oauth token/i

export function detectAfoVmPatchFields(body) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) {
    return { any: false, hasNote: false, hasSchedulable: false, hasProxyId: false, hasOwner: false, hasSupplier: false }
  }
  const hasNote = Object.hasOwn(body, 'note')
  const hasSchedulable = Object.hasOwn(body, 'schedulable')
  const hasProxyId = Object.hasOwn(body, 'proxy_id')
  const hasOwner = Object.hasOwn(body, 'owner_user_id') || Object.hasOwn(body, 'user_id')
  const hasSupplier =
    Object.hasOwn(body, 'supplier') ||
    Object.hasOwn(body, 'supplier_id') ||
    Object.hasOwn(body, 'supplier_name') ||
    Object.hasOwn(body, 'supplier_email') ||
    Object.hasOwn(body, 'supplier_tier') ||
    Object.hasOwn(body, 'external_source')
  return {
    any: hasNote || hasSchedulable || hasProxyId || hasOwner || hasSupplier,
    hasNote,
    hasSchedulable,
    hasProxyId,
    hasOwner,
    hasSupplier,
  }
}

export function validateAfoVmPatchFields({ body, currentVm, role, afoCfg, panelUsers, proxyPool }) {
  const flags = detectAfoVmPatchFields(body)
  if (!flags.any) return { ok: true, ...flags }

  let note
  if (flags.hasNote) {
    if (body.note !== null && typeof body.note !== 'string') {
      return { ok: false, status: 400, code: 'invalid_note', message: 'note must be a string or null' }
    }
    note = body.note === null ? '' : body.note.trim().slice(0, 500)
  }

  let schedulable
  if (flags.hasSchedulable) {
    if (typeof body.schedulable !== 'boolean') {
      return { ok: false, status: 400, code: 'invalid_request', message: 'schedulable must be a boolean' }
    }
    if (
      body.schedulable &&
      CREDENTIAL_FAILURE_RE.test(
        `${currentVm?.claude?.refresh_error || ''} ${currentVm?.schedule_disabled_reason || ''}`,
      )
    ) {
      return {
        ok: false,
        status: 409,
        code: 'credential_unavailable',
        message: '凭证已失效或吊销，请重新导入凭证后再开启调度',
      }
    }
    schedulable = body.schedulable
  }

  let nextOwner = currentVm?.owner_user_id || null
  if (flags.hasOwner) {
    if (role !== 'admin') {
      return { ok: false, status: 403, code: 'forbidden', message: '当前权限无法执行此操作' }
    }
    const rawOwner = Object.hasOwn(body, 'user_id') ? body.user_id : body.owner_user_id
    nextOwner = rawOwner === null || rawOwner === '' || rawOwner === undefined ? null : normalizeOwnerId(rawOwner)
    if (nextOwner && !afoCfg?.allow_external_owner_ids && panelUsers?.getById && !panelUsers.getById(nextOwner)) {
      return { ok: false, status: 404, code: 'user_not_found', message: 'user not found' }
    }
    const currentOrigin = currentVm?.origin || VM_ORIGIN.platform
    if (!nextOwner && currentOrigin === VM_ORIGIN.userCreated) {
      return {
        ok: false,
        status: 400,
        code: 'cannot_unassign_user_created',
        message: '自建 VM 不能收回进平台池，请删除',
      }
    }
  }

  let proxyId
  if (flags.hasProxyId) {
    if (role !== 'admin') {
      return { ok: false, status: 403, code: 'forbidden', message: '当前权限无法执行此操作' }
    }
    if (body.proxy_id === null || body.proxy_id === '') {
      proxyId = null
    } else if (typeof body.proxy_id !== 'string') {
      return { ok: false, status: 400, code: 'invalid_proxy_id', message: 'proxy_id must be a string or null' }
    } else {
      proxyId = body.proxy_id.trim()
      const row = proxyPool?.snapshot?.().proxies?.find((p) => p.id === proxyId)
      if (!row || !canBindProxyToVm(row, { owner_user_id: nextOwner }, { role })) {
        return { ok: false, status: 404, code: 'proxy_not_found', message: '所选出口不存在或不能绑到此槽位' }
      }
      const boundIds = Array.isArray(row.bound_vm_ids) ? row.bound_vm_ids : []
      const alreadyBound = boundIds.includes(currentVm.id)
      if (
        !alreadyBound &&
        (!row.enabled || row.status === 'dead' || row.blocked_reason || boundIds.length >= (row.bind_limit || 5))
      ) {
        return { ok: false, status: 409, code: 'proxy_unavailable', message: '所选出口已失效或已绑满' }
      }
    }
  }

  if (flags.hasSupplier) {
    if (role !== 'admin') {
      return { ok: false, status: 403, code: 'forbidden', message: '当前权限无法执行此操作' }
    }
    try {
      parseSupplierTagInput(body, {
        fallbackOwnerId: nextOwner,
        defaultSource: afoCfg?.enabled ? 'afo' : 'manual',
      })
    } catch (err) {
      return {
        ok: false,
        status: err?.status || 400,
        code: err?.code || 'invalid_supplier_tag',
        message: String(err?.message || err),
      }
    }
  }

  return {
    ok: true,
    ...flags,
    note,
    schedulable,
    nextOwner,
    proxyId,
  }
}

export async function applyAfoVmPatchFields({
  id,
  projectRoot,
  currentVm,
  validated,
  body,
  afoCfg,
  proxyPool,
  supplierTagStore,
  setScheduleOff,
  bindVmProxy,
  syncVmTimezoneFromProxy,
}) {
  if (!validated?.any) return { ok: true }
  if (validated.hasNote) {
    const updated = patchVmRecord(projectRoot, id, { note: validated.note })
    if (!updated) return { ok: false, status: 404, code: 'vm_not_found', message: 'vm not found' }
  }
  if (validated.hasOwner) {
    const origin = assignOriginForOwner(validated.nextOwner, {
      previousOrigin: currentVm?.origin || VM_ORIGIN.platform,
      actorRole: 'admin',
    })
    const updated = persistVmOwner(projectRoot, id, { ownerUserId: validated.nextOwner, origin })
    if (!updated) return { ok: false, status: 404, code: 'vm_not_found', message: 'vm not found' }
  }
  if (validated.hasProxyId) {
    if (validated.proxyId === null) {
      try {
        proxyPool?.unbindVm?.(id)
      } catch {}
      bindVmProxy(projectRoot, id, null)
    } else if (validated.proxyId && currentVm?.proxy?.id !== validated.proxyId) {
      const bound = proxyPool.bind(validated.proxyId, id)
      if (!bound?.ok) {
        return {
          ok: false,
          status: 400,
          code: bound?.error || 'proxy_bind_failed',
          message: bound?.error || 'proxy bind failed',
        }
      }
      bindVmProxy(projectRoot, id, proxyPool.getProxyForVm(id))
      await syncVmTimezoneFromProxy?.(projectRoot, proxyPool, id, { proxyId: validated.proxyId }).catch(() => null)
    }
  }
  if (validated.hasSchedulable) {
    const reason = validated.schedulable ? null : body?.reason || 'disabled'
    setScheduleOff(projectRoot, id, !validated.schedulable, { reason, preserveStatus: true })
  }
  if (validated.hasSupplier && supplierTagStore?.applyFromBody) {
    supplierTagStore.applyFromBody('vm', id, body, {
      fallbackOwnerId: validated.nextOwner,
      afoMode: false,
      defaultSource: afoCfg?.enabled ? 'afo' : 'manual',
    })
  }
  return { ok: true }
}

/**
 * Additional scoped `/api/integration/v1/*` routes for AFO runway coordination.
 * Called from `matchIntegrationRoute` after native routes.
 */
export function matchAfoIntegrationRoute(method, sub) {
  const m = String(method || 'GET').toUpperCase()

  // Backend mode inspection & runtime configuration
  if (sub === '/afo/mode') {
    if (m === 'GET') return { kind: 'delegate', scope: 'overview:read', panelPath: '/api/panel/afo/mode' }
    if (m === 'PATCH' || m === 'PUT') return { kind: 'delegate', scope: 'vms:write', panelPath: '/api/panel/afo/mode' }
  }

  // Indexed AFO usage aggregation (billable vs supplier self-use split + optional recent logs)
  if (m === 'GET' && sub === '/afo/usage') {
    return { kind: 'delegate', scope: 'overview:read', panelPath: '/api/panel/afo/usage' }
  }

  // Aggregated supplier catalog
  if (m === 'GET' && sub === '/suppliers') {
    return { kind: 'delegate', scope: 'vms:read', panelPath: '/api/panel/suppliers' }
  }

  // VM creation capability probe & lifecycle/tagging extensions
  if (m === 'GET' && sub === '/vms/create-options') {
    return { kind: 'delegate', scope: 'vms:read', panelPath: '/api/panel/vms/create-options' }
  }

  let match = new RegExp(`^/vms/${ID_PART}$`).exec(sub)
  if (match && m === 'PATCH') {
    return {
      kind: 'delegate',
      scope: 'vms:write',
      panelPath: `/api/panel/vms/${match[1]}`,
      sanitizeBody: (body) => sanitizeVmPatchBody(body),
    }
  }

  match = new RegExp(`^/vms/${ID_PART}/supplier$`).exec(sub)
  if (match && (m === 'PATCH' || m === 'PUT')) {
    return {
      kind: 'delegate',
      scope: 'vms:write',
      panelPath: `/api/panel/vms/${match[1]}/supplier`,
      sanitizeBody: (body) => sanitizeSupplierPatchBody(body),
    }
  }

  match = new RegExp(`^/vms/${ID_PART}/owner$`).exec(sub)
  if (match && m === 'PATCH') {
    return {
      kind: 'delegate',
      scope: 'vms:write',
      panelPath: `/api/panel/vms/${match[1]}/owner`,
    }
  }

  match = new RegExp(`^/vms/${ID_PART}/(restart|schedulable|recover|test-chat)$`).exec(sub)
  if (match && m === 'POST') {
    return { kind: 'delegate', scope: 'vms:write', panelPath: `/api/panel/vms/${match[1]}/${match[2]}` }
  }

  match = new RegExp(`^/vms/${ID_PART}/probe$`).exec(sub)
  if (match && m === 'POST') {
    return { kind: 'delegate', scope: 'vms:read', panelPath: `/api/panel/vms/${match[1]}/probe` }
  }

  match = new RegExp(`^/vms/${ID_PART}/cooldown/clear$`).exec(sub)
  if (match && m === 'POST') {
    return { kind: 'delegate', scope: 'vms:write', panelPath: `/api/panel/vms/${match[1]}/cooldown/clear` }
  }

  // Drop the imported account but keep the slot (e.g. an idle slot handed back after a failed
  // onboarding). The panel handler only lets a token clear slots that it created itself.
  match = new RegExp(`^/vms/${ID_PART}/credential/clear$`).exec(sub)
  if (match && m === 'POST') {
    return {
      kind: 'delegate',
      scope: 'credentials:write',
      panelPath: `/api/panel/vms/${match[1]}/credential/clear`,
    }
  }

  // Gemini environment extensions
  match = new RegExp(`^/gemini/environments/${ID_PART}$`).exec(sub)
  if (match && m === 'PATCH') {
    return {
      kind: 'delegate',
      scope: 'vms:write',
      panelPath: `/api/panel/gemini/environments/${match[1]}`,
      sanitizeBody: (body) => sanitizeGeminiPatchBody(body),
    }
  }

  match = new RegExp(`^/gemini/environments/${ID_PART}/stats$`).exec(sub)
  if (m === 'GET' && match) {
    return { kind: 'delegate', scope: 'vms:read', panelPath: `/api/panel/gemini/environments/${match[1]}/stats` }
  }

  match = new RegExp(`^/gemini/environments/${ID_PART}/supplier$`).exec(sub)
  if (match && (m === 'PATCH' || m === 'PUT')) {
    return {
      kind: 'delegate',
      scope: 'vms:write',
      panelPath: `/api/panel/gemini/environments/${match[1]}/supplier`,
      sanitizeBody: (body) => sanitizeSupplierPatchBody(body),
    }
  }

  match = new RegExp(`^/gemini/environments/${ID_PART}/owner$`).exec(sub)
  if (match && m === 'PATCH') {
    return {
      kind: 'delegate',
      scope: 'vms:write',
      panelPath: `/api/panel/gemini/environments/${match[1]}/owner`,
    }
  }

  match = new RegExp(`^/gemini/environments/${ID_PART}/import$`).exec(sub)
  if (match && m === 'POST') {
    return {
      kind: 'delegate',
      scope: 'credentials:write',
      panelPath: `/api/panel/gemini/environments/${match[1]}/import`,
    }
  }

  match = new RegExp(`^/gemini/environments/${ID_PART}/proxy$`).exec(sub)
  if (match && m === 'PUT') {
    return {
      kind: 'delegate',
      scope: 'vms:write',
      panelPath: `/api/panel/gemini/environments/${match[1]}/proxy`,
    }
  }

  match = new RegExp(`^/gemini/environments/${ID_PART}/proxy/probe$`).exec(sub)
  if (match && m === 'POST') {
    return {
      kind: 'delegate',
      scope: 'vms:read',
      panelPath: `/api/panel/gemini/environments/${match[1]}/proxy/probe`,
    }
  }

  match = new RegExp(`^/gemini/environments/${ID_PART}/fingerprint/reset$`).exec(sub)
  if (match && m === 'POST') {
    return {
      kind: 'delegate',
      scope: 'vms:write',
      panelPath: `/api/panel/gemini/environments/${match[1]}/fingerprint/reset`,
    }
  }

  match = new RegExp(`^/gemini/environments/${ID_PART}/(models|refresh|schedulable|recover|test-chat)$`).exec(sub)
  if (match && m === 'POST') {
    return {
      kind: 'delegate',
      scope: 'vms:write',
      panelPath: `/api/panel/gemini/environments/${match[1]}/${match[2]}`,
    }
  }

  match = new RegExp(`^/gemini/environments/${ID_PART}/test-chat/${ID_PART}$`).exec(sub)
  if (match && (m === 'GET' || m === 'DELETE')) {
    return {
      kind: 'delegate',
      scope: m === 'GET' ? 'vms:read' : 'vms:write',
      panelPath: `/api/panel/gemini/environments/${match[1]}/test-chat/${match[2]}`,
    }
  }

  return null
}

/**
 * Panel admin routes for AFO backend mode, supplier catalog, VM supplier tagging,
 * and VM restart. Caller has already passed panel authentication and admin ACL.
 */
export async function handleAfoPanelRoute(
  req,
  res,
  pathname,
  {
    backendModeStore,
    supplierTagStore,
    afoKeyMetaStore = null,
    apiEndpointStore = null,
    db = null,
    cfg,
    routingConfig,
    proxyPool,
    panelUsers,
    fillTimezoneFromExit,
    kernelWatchdog,
    listGeminiEnvs,
    panel,
    json,
    readBody,
    stopSlotImpl = stopSlot,
    powerOnSlotImpl = powerOnSlot,
  },
) {
  // GET / PUT / PATCH /api/panel/afo/mode
  if (pathname === '/api/panel/afo/mode') {
    if (req.method === 'GET') {
      json(res, 200, { ok: true, data: backendModeStore.getView() })
      return true
    }
    if (req.method === 'PUT' || req.method === 'PATCH') {
      const body = await readBody(req, 16 * 1024).catch(() => null)
      if (!body || typeof body !== 'object' || Array.isArray(body)) {
        json(res, 400, { ok: false, error: { code: 'invalid_json', message: 'Request body must be a JSON object' } })
        return true
      }
      try {
        const updated = backendModeStore.updateConfig(body)
        json(res, 200, { ok: true, data: updated })
      } catch (err) {
        json(res, err?.status || 400, {
          ok: false,
          error: { code: err?.code || 'invalid_afo_mode_config', message: String(err?.message || err) },
        })
      }
      return true
    }
    return false
  }

  // GET /api/panel/afo/usage — indexed usage aggregation with billable vs self-use split
  if (req.method === 'GET' && pathname === '/api/panel/afo/usage') {
    const reqUrl = new URL(req.url || pathname, 'http://127.0.0.1')
    const query = Object.fromEntries(reqUrl.searchParams.entries())
    const vms = listVms(cfg.paths.project, routingConfig)
    let geminiEnvs = []
    if (typeof listGeminiEnvs === 'function') {
      try {
        geminiEnvs = (await listGeminiEnvs()) || []
      } catch {
        geminiEnvs = []
      }
    }
    const apiEndpoints = apiEndpointStore?.listRaw?.() || []
    const data = queryAfoUsage({
      db,
      supplierTagStore,
      afoKeyMetaStore,
      vms,
      geminiEnvs,
      apiEndpoints,
      query,
    })
    json(res, 200, { ok: true, data })
    return true
  }

  // GET /api/panel/suppliers — aggregated supplier catalog across VMs + Gemini environments + API endpoints
  if (req.method === 'GET' && pathname === '/api/panel/suppliers') {
    const vms = listVms(cfg.paths.project, routingConfig)
    let geminiEnvs = []
    if (typeof listGeminiEnvs === 'function') {
      try {
        geminiEnvs = (await listGeminiEnvs()) || []
      } catch {
        geminiEnvs = []
      }
    }
    const apiEndpoints = apiEndpointStore?.listRaw?.() || []
    const suppliers = supplierTagStore.aggregateCatalog({ vms, geminiEnvs, apiEndpoints })
    json(res, 200, { ok: true, data: { suppliers, total: suppliers.length } })
    return true
  }

  // PATCH / PUT /api/panel/vms/:id/supplier
  const vmSupplierMatch = /^\/api\/panel\/vms\/([^/]+)\/supplier$/.exec(pathname)
  if (vmSupplierMatch && (req.method === 'PATCH' || req.method === 'PUT')) {
    const id = vmSupplierMatch[1]
    if (!isValidVmId(id)) {
      json(res, 400, { ok: false, error: { code: 'invalid_vm_id', message: 'invalid vm id' } })
      return true
    }
    const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
    return await withVmLock(vmPath, async () => {
      let vm = getVm(cfg.paths.project, id)
      if (!vm) {
        json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'vm not found' } })
        return true
      }
      const body = await readBody(req, 16 * 1024).catch(() => null)
      if (!body || typeof body !== 'object' || Array.isArray(body)) {
        json(res, 400, { ok: false, error: { code: 'invalid_json', message: 'Request body must be a JSON object' } })
        return true
      }
      const afoCfg = backendModeStore.getConfig()
      if (Object.hasOwn(body, 'owner_user_id') || Object.hasOwn(body, 'user_id')) {
        const rawOwner = Object.hasOwn(body, 'owner_user_id') ? body.owner_user_id : body.user_id
        const nextOwner = rawOwner === null || rawOwner === '' ? null : normalizeOwnerId(rawOwner)
        if (nextOwner && !afoCfg.allow_external_owner_ids && panelUsers?.getById && !panelUsers.getById(nextOwner)) {
          json(res, 404, { ok: false, error: { code: 'user_not_found', message: 'user not found' } })
          return true
        }
        const origin = assignOriginForOwner(nextOwner, {
          previousOrigin: vm.origin || VM_ORIGIN.platform,
          actorRole: 'admin',
        })
        vm = persistVmOwner(cfg.paths.project, id, { ownerUserId: nextOwner, origin }) || vm
      }
      let tag
      try {
        tag = supplierTagStore.applyFromBody('vm', id, body, {
          fallbackOwnerId: vm.owner_user_id || null,
          afoMode: false,
          defaultSource: afoCfg.enabled ? 'afo' : 'manual',
        })
      } catch (err) {
        json(res, err?.status || 400, {
          ok: false,
          error: { code: err?.code || 'invalid_supplier_tag', message: String(err?.message || err) },
        })
        return true
      }
      const view = attachSupplierFields(summarizeVm(vm, cfg.paths.project, routingConfig), tag)
      json(res, 200, {
        ok: true,
        data: {
          id,
          supplier: view.supplier,
          supplier_id: view.supplier_id,
          supplier_name: view.supplier_name,
          owner_user_id: view.owner_user_id,
          vm: view,
        },
      })
      return true
    })
  }

  // POST /api/panel/vms/:id/restart — stop then power on under VM lock
  const vmRestartMatch = /^\/api\/panel\/vms\/([^/]+)\/restart$/.exec(pathname)
  if (vmRestartMatch && req.method === 'POST') {
    const id = vmRestartMatch[1]
    if (!isValidVmId(id)) {
      json(res, 400, { ok: false, error: { code: 'invalid_vm_id', message: 'invalid vm id' } })
      return true
    }
    const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
    return await withVmLock(vmPath, async () => {
      const existing = getVm(cfg.paths.project, id)
      if (!existing) {
        json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'vm not found' } })
        return true
      }
      const halt = await stopSlotImpl(existing)
      if (!halt.ok) {
        json(res, 500, {
          ok: false,
          error: { code: halt.code || 'runtime_stop_failed', message: halt.error || 'runtime stop failed' },
        })
        return true
      }
      patchVmRecord(cfg.paths.project, id, (record) => {
        record.status = 'stopped'
        if (
          (record.runtime && typeof record.runtime === 'object') ||
          (halt.runtime && typeof halt.runtime === 'object')
        ) {
          record.runtime = {
            ...(record.runtime && typeof record.runtime === 'object' ? record.runtime : {}),
            ...(halt.runtime && typeof halt.runtime === 'object' ? halt.runtime : {}),
            stopped: true,
            pid: null,
            ip: null,
          }
        }
        migrateScheduleRecord(record)
        applyScheduleOff(record, true, { reason: 'stopped' })
      })

      const afoCfg = backendModeStore.getConfig()
      const started = await powerOnSlotImpl({
        projectRoot: cfg.paths.project,
        id,
        proxyPool,
        routing: routingConfig,
        fillTimezone: fillTimezoneFromExit,
        by: 'restart',
        afoBackendModeStore: backendModeStore,
        runtimeOptions: { bindSubscription: req.apiKeyKind === 'master' || afoCfg.auto_bind_crag_subscription },
      })
      if (!started.ok) {
        json(res, started.status || 500, {
          ok: false,
          error: { code: started.code || 'runtime_start_failed', message: started.error || 'runtime start failed' },
        })
        return true
      }
      releaseKernelInstallSafetyHold(cfg.paths.project, id, kernelWatchdog)
      const tag = supplierTagStore.get('vm', id)
      const vmView = attachSupplierFields(
        panel.publicVmBootView(summarizeVm(started.vm, cfg.paths.project, routingConfig)),
        tag,
      )
      json(res, 200, {
        ok: true,
        data: {
          vm: vmView,
          restarted: true,
          boot: panel.publicSlotBoot(started.boot),
        },
      })
      return true
    })
  }

  return false
}
