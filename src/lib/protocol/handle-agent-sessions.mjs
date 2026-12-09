/**
 * Default-open `POST /v1/agent/sessions` gateway handler for CRAG V5.1 `native_multisession`.
 *
 * Security & routing invariants:
 * - Default ALLOWED for authenticated Claude-eligible callers via `keyAllowsAgentSessions`
 *   (unless explicitly opted out per-key or globally) and any ready CRAG v2 slot where
 *   `isNativeMultisessionSlot` is true (default true unless explicitly opted out to
 *   `co_located_256m`) within the key's VM/owner/pool scope.
 * - Sticky `session_id` routing keeps multi-turn agent sessions pinned to the same slot
 *   (where `/crag/sessions/<sid>/` transcript & `--resume` state live).
 * - Client disconnect / `AbortSignal` destroys the upstream socket stream and fires
 *   `POST /internal/v1/cancel` to tear down the worker sandbox immediately.
 * - Terminal usage & cost are extracted from the stream's final `result` event (or JSON
 *   `result` payload) and billed to the managed API key and request log.
 */
import crypto from 'node:crypto'
import { inboundBodyLimit } from '../core/config.mjs'
import {
  ErrorCode,
  ErrorType,
  extractCragLicenseCode,
  isCragLicenseInvalidResult,
  makeError,
  resolveLicenseInvalidRetryDelayMs,
  rewriteClient503To429,
  sanitizeClientLicenseInvalidError,
  sleepWithAbort,
} from '../core/errors.mjs'
import { makeApiKeyGateError } from '../admin/api-keys.mjs'
import { keyModelError } from '../admin/key-models.mjs'
import {
  keyAllowsAgentSessions,
  keyAllowsVm,
  keyScopeFromRequest,
  resolvePoolAccessForKey,
  vmPoolDenial,
} from '../admin/key-scope.mjs'
import { costColumnsFromUsage } from '../admin/pricing.mjs'
import { bindResponseLogPersistence, presentedApiKeyForLog } from '../admin/request-log.mjs'
import { ownerScopeFromRequest, vmMatchesOwnerScope } from '../admin/resource-owner.mjs'
import { isNativeNodeVm } from '../cluster/placement.mjs'
import { getCacheRuntime } from '../cache/index.mjs'
import { getDb, isDbOpen } from '../db/database.mjs'
import { SchedulerPoolsRepo } from '../db/repos/scheduler-pools-repo.mjs'
import { applySseSocketTuning, corsHeaders } from '../http/respond.mjs'
import { requestedPoolIdFromHeaders } from './pool-prompt-policy.mjs'
import { modelMatchesAllowlist } from '../pool/slot-model-gate.mjs'
import {
  SchedulerUnavailableError,
  VIRTUAL_POOL_IDS,
  formatNodeKey,
  formatSchedulerError,
  inferModelFamily,
} from '../scheduler/scheduler-runtime.mjs'
import { dispatchRustAgentSession, kernelFaults } from '../transport/rust-kernel-client.mjs'
import { isNativeMultisessionSlot, resolveCragKernelVersion, resolveKernelDataplane } from '../vm/slot-engine.mjs'
import { isCodexVm } from '../vm/vm-kind.mjs'
import { listVms as defaultListVms } from '../vm/vm-registry.mjs'
import { slotExec as defaultSlotExec } from '../vm/slot-runtime.mjs'

function resolveActivePoolsRepo(poolsRepo) {
  if (poolsRepo) return poolsRepo
  if (!isDbOpen()) return null
  return new SchedulerPoolsRepo(getDb())
}

function loadPoolForFallbackChain(poolId, repo) {
  if (!poolId || !repo?.get) return null
  const cache = getCacheRuntime()
  if (
    cache?.client?.enabled &&
    cache.entity?.getPoolAccessSync &&
    (repo.db?.engine === 'postgres' || cache.client.hasRedis)
  ) {
    return cache.entity.getPoolAccessSync(`pool:${poolId}`, () => repo.get(poolId) || null)
  }
  return repo.get(poolId) || null
}

function collectAuthorizedChainClaudeVmIds(poolAccess, repo, maxDepth = 4) {
  const ids = new Set()
  for (const m of poolAccess?.allowedMembers || []) {
    if (m?.node_type === 'claude_vm' && m.node_id) ids.add(m.node_id)
  }
  const startPool = poolAccess?.effectivePool
  if (!startPool?.fallback_pool_id || !repo?.get) return ids
  const isStrictPool = poolAccess.mode === 'strict_pool'
  const allowedPoolSet = new Set(poolAccess.allowedPoolIds || [])
  const seen = new Set([startPool.id])
  let cur = startPool
  while (cur?.fallback_pool_id && seen.size < maxDepth) {
    const fbId = String(cur.fallback_pool_id).trim()
    if (!fbId || seen.has(fbId)) break
    seen.add(fbId)
    const fbPool = loadPoolForFallbackChain(fbId, repo)
    if (!fbPool) break
    if (fbPool.enabled !== false && (!isStrictPool || allowedPoolSet.has(fbId))) {
      for (const m of fbPool.members || []) {
        if (m?.enabled !== false && m.node_type === 'claude_vm' && m.node_id) {
          ids.add(m.node_id)
        }
      }
    }
    cur = fbPool
  }
  return ids
}

function responseClosed(res) {
  return !!(res?.destroyed || res?.writableEnded || res?.closed)
}

function bindClientAbort(req, res) {
  const abortController = new AbortController()
  let settled = false
  const onGone = () => {
    if (settled || res?.writableEnded) return
    if (!abortController.signal.aborted) abortController.abort(new Error('client_aborted'))
  }
  req?.once?.('aborted', onGone)
  res?.once?.('close', onGone)
  if (req?.signal) {
    if (req.signal.aborted) onGone()
    else req.signal.addEventListener('abort', onGone, { once: true })
  }
  return {
    signal: abortController.signal,
    settle() {
      settled = true
      req?.off?.('aborted', onGone)
      res?.off?.('close', onGone)
      req?.signal?.removeEventListener?.('abort', onGone)
    },
  }
}

function hasValidAgentPrompt(body) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) return false
  if (typeof body.prompt === 'string' && body.prompt.length > 0) return true
  if (Array.isArray(body.prompt) && body.prompt.length > 0) return true
  if (typeof body.message?.content === 'string' && body.message.content.length > 0) return true
  if (Array.isArray(body.message?.content) && body.message.content.length > 0) return true
  if (Array.isArray(body.messages) && body.messages.some((m) => m?.role === 'user' && m?.content != null)) return true
  return false
}

function resolveAgentTenantPrincipal(req) {
  if (req?.apiKeyRecord?.id != null && String(req.apiKeyRecord.id).trim()) {
    return `managed:${String(req.apiKeyRecord.id).trim()}`
  }
  if (req?.apiKeyKind === 'master') return 'master'
  if (req?.panelRole === 'admin') {
    const adminId = String(req.panelUser?.id || req.panelUserId || 'admin').trim() || 'admin'
    return `panel:${adminId}`
  }
  return `kind:${String(req?.apiKeyKind || 'panel').trim() || 'panel'}`
}

/**
 * Binds caller-supplied `session_id` to the authenticated tenant principal so two
 * allowlisted API keys sharing a `native_multisession` slot can never collide on,
 * `--resume`, or cancel each other's CRAG kernel session.
 */
export function deriveScopedKernelSessionId(tenantPrincipal, sessionId) {
  const digest = crypto
    .createHash('sha256')
    .update('vm2api-agent-session-v1\0')
    .update(String(tenantPrincipal || 'panel'))
    .update('\0')
    .update(String(sessionId || ''))
    .digest('hex')
    .slice(0, 48)
  return `ks_${digest}`
}

export function createHandleAgentSessions(deps = {}) {
  const {
    json,
    readBody,
    requireAuth,
    requireAuthAsync,
    cfg,
    requestLog,
    apiKeyStore,
    stats = { requests: 0, errors: 0 },
    getRoutingConfig = () => ({}),
    getPoolScheduler = () => null,
    schedulerRuntime = null,
    getSchedulerRuntime = null,
    poolsRepo = null,
    admitCragInference = null,
    resyncCragLicense = null,
    licenseInvalidRetryDelayMs = undefined,
    geminiOwnerMap = () => new Map(),
    apiEndpointStore = null,
    listVms = defaultListVms,
    slotExec = defaultSlotExec,
    dispatchAgentSession = dispatchRustAgentSession,
    env = process.env,
  } = deps

  const resolveSchedulerRuntime = () =>
    (typeof getSchedulerRuntime === 'function' ? getSchedulerRuntime() : schedulerRuntime) ||
    (typeof getPoolScheduler === 'function'
      ? getPoolScheduler()?.schedulerRuntime
      : deps.poolScheduler?.schedulerRuntime) ||
    null

  const getRouting = () => (typeof getRoutingConfig === 'function' ? getRoutingConfig() : deps.routingConfig) || {}

  function resolveGroupRate(req) {
    const projected = req?.apiKeyRecord?._authProjection?.groupRateMultiplier
    if (Number.isFinite(Number(projected))) return Number(projected)
    const groupId = req?.apiKeyRecord?.group_id ?? 1
    try {
      return deps.groupsRepo?.rateMultiplier?.(groupId) ?? 1
    } catch {
      return 1
    }
  }

  async function authenticateRequest(req, res) {
    if (typeof requireAuthAsync === 'function') return requireAuthAsync(req, res)
    if (typeof requireAuth === 'function') return requireAuth(req, res)
    return true
  }

  async function acquireManagedKey(managedKey) {
    if (!managedKey || !apiKeyStore) return { ok: true }
    if (typeof apiKeyStore.acquireAsync === 'function') return apiKeyStore.acquireAsync(managedKey)
    if (typeof apiKeyStore.acquire === 'function') return apiKeyStore.acquire(managedKey)
    return { ok: true }
  }

  function releaseManagedKey(managedKey) {
    if (!managedKey || !apiKeyStore) return
    try {
      apiKeyStore.release?.(managedKey)
    } catch {}
  }

  async function handleAgentSessions(req, res, pathName = '/v1/agent/sessions') {
    stats.requests++
    const protocol = 'anthropic.agent_sessions'
    const logCtx = requestLog?.start
      ? requestLog.start(req, { protocol, pathName })
      : { request_id: crypto.randomUUID() }
    requestLog?.bindLifecycle?.(logCtx, req, res)
    res._kinRequestId = logCtx.request_id
    requestLog?.tapResponse?.(logCtx, res)

    const logBag = {
      protocol,
      model: null,
      stream: true,
      upstream_status: null,
      vm_id: null,
      account_id: null,
      session_id: null,
      usage: null,
      error_code: null,
      error_message: null,
      via: 'rust-kernel',
      final_state: null,
    }

    const logPersister = bindResponseLogPersistence(
      res,
      () => {
        if (!requestLog?.finish) return
        try {
          requestLog.finish(logCtx, {
            status: res.statusCode || 0,
            api_key_kind: req.apiKeyKind || null,
            api_key_id: req.apiKeyRecord?.id || null,
            user_id: req.apiKeyRecord?.user_id ?? null,
            group_id: req.apiKeyRecord?.group_id ?? 1,
            rate_multiplier: resolveGroupRate(req),
            ...logBag,
          })
        } catch {
          requestLog?.abort?.(logCtx)
        }
      },
      { requestLog, logCtx },
    )

    let threw = false
    try {
      return await runHandleAgentSessions(req, res, protocol, logCtx, logBag)
    } catch (err) {
      threw = true
      throw err
    } finally {
      logPersister.settleOnExit({ threw })
    }
  }

  async function runHandleAgentSessions(req, res, protocol, logCtx, logBag) {
    if (!(await authenticateRequest(req, res))) {
      logBag.error_code = req.authError?.code || ErrorCode.INVALID_API_KEY
      logBag.error_message = req.authError?.message || 'Invalid credentials'
      logBag.api_key_presented = presentedApiKeyForLog(req.presentedApiKey)
      return
    }

    const routing = getRouting()
    const access = keyAllowsAgentSessions(req, { routing, env })
    if (!access.allowed) {
      stats.errors++
      logBag.error_code = access.code
      logBag.error_message = access.message
      logBag.final_state = 'rejected'
      return json(
        res,
        403,
        makeError({
          type: ErrorType.PERMISSION,
          code: access.code,
          message: access.message,
          status: 403,
        }).body,
      )
    }

    let body
    try {
      body = await readBody(req, inboundBodyLimit(routing, cfg?.limits?.max_body_bytes))
    } catch (error) {
      stats.errors++
      logBag.error_code = error?.body?.error?.code || ErrorCode.INVALID_JSON
      logBag.error_message = error?.body?.error?.message || String(error?.message || error)
      logBag.final_state = 'rejected'
      return json(
        res,
        error?.status || 400,
        error?.body ||
          makeError({
            type: ErrorType.INVALID_REQUEST,
            code: ErrorCode.INVALID_JSON,
            message: String(error?.message || error),
            status: 400,
          }).body,
      )
    }

    if (!hasValidAgentPrompt(body)) {
      stats.errors++
      logBag.error_code = 'invalid_request_error'
      logBag.error_message = 'agent session requires prompt or user message'
      logBag.final_state = 'rejected'
      return json(
        res,
        400,
        makeError({
          type: ErrorType.INVALID_REQUEST,
          code: 'invalid_request_error',
          message: 'agent session requires prompt or user message',
          status: 400,
        }).body,
      )
    }

    logBag.stream = body.stream !== false
    if (typeof body.model === 'string' && body.model.trim()) {
      logBag.model = body.model.trim()
    }
    const modelDenied = keyModelError(req, logBag.model, { anthropic: true })
    if (modelDenied) {
      stats.errors++
      logBag.error_code = modelDenied.body.error.code
      logBag.error_message = modelDenied.body.error.message
      logBag.final_state = 'rejected'
      return json(res, modelDenied.status, modelDenied.body)
    }

    const projectRoot = cfg?.paths?.project || ''
    const allVms = listVms(projectRoot) || []
    const ownerScope = ownerScopeFromRequest(req, apiKeyStore?.users)
    const rawScope = keyScopeFromRequest(req)
    const requestedPoolId = requestedPoolIdFromHeaders(req.headers || {})
    const keyRec = req.apiKeyRecord || null
    const explicitPoolIntent = Boolean(
      requestedPoolId ||
        keyRec?.pool_binding_mode === 'strict_pool' ||
        keyRec?.default_pool_id ||
        (Array.isArray(keyRec?.allowed_pool_ids) && keyRec.allowed_pool_ids.length > 0),
    )
    const activePoolsRepo = resolveActivePoolsRepo(poolsRepo)
    let poolAccess = resolvePoolAccessForKey({
      key: keyRec,
      apiKeyKind: req.apiKeyKind || null,
      requestedPoolId,
      model: logBag.model,
      vms: allVms,
      poolsRepo: activePoolsRepo,
      geminiOwnerMap: typeof geminiOwnerMap === 'function' ? geminiOwnerMap() : null,
      apiEndpoints: apiEndpointStore?.listRaw?.() || null,
      ownerScope,
    })
    if (
      !poolAccess.ok &&
      poolAccess.reason === 'missing' &&
      !explicitPoolIntent &&
      rawScope.vm_pool_id &&
      !rawScope.vm_pool_error
    ) {
      poolAccess = {
        ok: true,
        legacy: true,
        mode: 'legacy_scope',
        originPool: null,
        effectivePool: null,
        allowedMembers: null,
      }
    }
    if (!poolAccess.ok) {
      if (!explicitPoolIntent) {
        const legacyDenial = vmPoolDenial(rawScope)
        if (legacyDenial) {
          stats.errors++
          logBag.error_code = legacyDenial.code
          logBag.error_message = legacyDenial.message
          logBag.final_state = 'rejected'
          return json(
            res,
            403,
            makeError({
              type: ErrorType.PERMISSION,
              code: legacyDenial.code,
              message: legacyDenial.message,
              status: 403,
            }).body,
          )
        }
      }
      stats.errors++
      const status = poolAccess.status || 403
      logBag.error_code = poolAccess.code || 'pool_unavailable'
      logBag.error_message = poolAccess.message || '分组池不可用'
      logBag.final_state = 'rejected'
      return json(
        res,
        status,
        makeError({ type: ErrorType.PERMISSION, code: logBag.error_code, message: logBag.error_message, status }).body,
      )
    }
    const poolAllowedVmSet = !poolAccess.legacy ? collectAuthorizedChainClaudeVmIds(poolAccess, activePoolsRepo) : null
    const scope =
      !poolAccess.legacy && poolAccess.effectivePool
        ? {
            ...rawScope,
            vm_pool_id: poolAccess.effectivePool.id,
            vm_pool_error: null,
            allowed_vms: [...poolAllowedVmSet],
          }
        : rawScope
    if (poolAccess.legacy) {
      const poolDenial = vmPoolDenial(scope)
      if (poolDenial) {
        stats.errors++
        logBag.error_code = poolDenial.code
        logBag.error_message = poolDenial.message
        logBag.final_state = 'rejected'
        return json(
          res,
          403,
          makeError({ type: ErrorType.PERMISSION, code: poolDenial.code, message: poolDenial.message, status: 403 })
            .body,
        )
      }
    }

    const scopedCragSlots = allVms.filter((vm) => {
      if (!vm?.id || isCodexVm(vm) || isNativeNodeVm(vm)) return false
      if (resolveKernelDataplane(vm, routing) !== 'crag' || resolveCragKernelVersion(vm, routing) !== 'v2') return false
      if (!keyAllowsVm(scope, vm)) return false
      if (!vmMatchesOwnerScope(vm, ownerScope)) return false
      if (poolAllowedVmSet && !poolAllowedVmSet.has(vm.id)) return false
      return true
    })

    const authorizedSlots = scopedCragSlots.filter((vm) => isNativeMultisessionSlot(vm, routing))
    if (!authorizedSlots.length) {
      stats.errors++
      logBag.error_code = 'native_multisession_required'
      logBag.error_message = 'No native_multisession-authorized CRAG slot is available for this key'
      logBag.final_state = 'rejected'
      return json(
        res,
        403,
        makeError({
          type: ErrorType.PERMISSION,
          code: 'native_multisession_required',
          message: logBag.error_message,
          status: 403,
        }).body,
      )
    }

    const panelDiagnostics =
      req?.apiKeyKind === 'master' && Boolean(req?.headers?.['x-kin-pin-vm'] || req?.headers?.['x-kin-vm-id'])
    const pinVmId = panelDiagnostics
      ? String(req.headers?.['x-kin-pin-vm'] || req.headers?.['x-kin-vm-id'] || '').trim() || null
      : null

    const readySlots = authorizedSlots.filter((vm) => {
      if (vm.schedulable === false) return false
      const st = String(vm.status || 'running').toLowerCase()
      if (st === 'stopped' || st === 'paused' || st === 'disabled') return false
      if (kernelFaults.has(vm.id)) return false
      if (
        vm.policy?.allowed_models?.length &&
        (!logBag.model || !modelMatchesAllowlist(logBag.model, vm.policy.allowed_models))
      ) {
        return false
      }
      return true
    })
    if (!readySlots.length) {
      stats.errors++
      logBag.error_code = 'agent_session_slot_unavailable'
      logBag.error_message = 'All authorized native_multisession slots are currently unavailable'
      logBag.final_state = 'error'
      const rawErr = makeError({
        type: ErrorType.OVERLOADED,
        code: 'agent_session_slot_unavailable',
        message: logBag.error_message,
        status: 503,
      })
      const out = rewriteClient503To429(rawErr, { panelDiagnostics })
      if (out.retryAfterSec) res.setHeader?.('retry-after', String(out.retryAfterSec))
      return json(res, out.status, out.body)
    }

    const rawSessionId =
      (typeof body.session_id === 'string' && body.session_id.trim()) ||
      String(req.headers?.['x-claude-code-session-id'] || req.headers?.['x-session-id'] || '').trim()
    const sessionId = rawSessionId || crypto.randomUUID()
    logBag.session_id = sessionId

    const tenantPrincipal = resolveAgentTenantPrincipal(req)
    const kernelSessionId = deriveScopedKernelSessionId(tenantPrincipal, sessionId)
    logBag.scheduler_session_id = kernelSessionId

    const rt = resolveSchedulerRuntime()
    if (!rt || typeof rt.acquireNode !== 'function') {
      stats.errors++
      logBag.error_code = 'scheduler_unavailable'
      logBag.error_message = 'Rust scheduler sidecar is unavailable'
      logBag.final_state = 'scheduler_unavailable'
      const rawErr = makeError({
        type: ErrorType.API,
        code: 'scheduler_unavailable',
        message: logBag.error_message,
        status: 503,
      })
      const out = rewriteClient503To429({ status: 503, retryAfterSec: 1, body: rawErr.body }, { panelDiagnostics })
      if (out.retryAfterSec) res.setHeader?.('retry-after', String(out.retryAfterSec))
      return json(res, out.status, out.body)
    }

    const managedKey = req.apiKeyRecord || null
    if (managedKey) {
      const keyGate = await acquireManagedKey(managedKey)
      if (!keyGate.ok) {
        stats.errors++
        logBag.error_code = keyGate.code
        logBag.error_message = keyGate.message
        logBag.final_state = 'rejected'
        const err = makeApiKeyGateError(keyGate)
        if (err.headers) {
          for (const [k, v] of Object.entries(err.headers)) {
            if (v != null) res.setHeader?.(k, v)
          }
        }
        return json(res, err.status, err.body)
      }
    }

    const clientAbort = bindClientAbort(req, res)
    let activeLeaseId = null
    let leaseCommitted = false
    let commitLeasePromise = null
    const releaseActiveLeaseNow = async (payload) => {
      if (commitLeasePromise) {
        await commitLeasePromise.catch(() => {})
        commitLeasePromise = null
      }
      const lid = activeLeaseId
      activeLeaseId = null
      if (!lid) return
      try {
        await rt.releaseLease?.(lid, payload)
      } catch {}
    }

    let streamingHeadersSent = false
    let streamingContentType = ''
    const recordTerminalBilling = (terminalUsage) => {
      if (!terminalUsage) return
      const model = terminalUsage.model || logBag.model
      const usage = terminalUsage.usage || null
      if (model) logBag.model = model
      if (usage) logBag.usage = usage
      const priced = costColumnsFromUsage(usage || {}, model)
      Object.assign(logBag, priced)
      if (terminalUsage.officialCost != null) {
        logBag.total_cost = terminalUsage.officialCost
      }
      if (managedKey && apiKeyStore?.recordUsage && (usage || terminalUsage.officialCost != null)) {
        try {
          apiKeyStore.recordUsage(managedKey, usage || {}, {
            model,
            rateMultiplier: resolveGroupRate(req),
            officialCost: terminalUsage.officialCost ?? priced.total_cost,
          })
        } catch {}
      }
    }

    try {
      let acquired
      try {
        acquired = await rt.acquireNode(
          {
            requestId: crypto.randomUUID(),
            attemptNo: 1,
            originPoolId:
              poolAccess.originPool?.id || poolAccess.effectivePool?.id || scope.vm_pool_id || VIRTUAL_POOL_IDS.claude,
            apiKeyRecord: req.apiKeyRecord || null,
            apiKeyKind: req.apiKeyKind || null,
            poolAccess,
            ownerScope,
            allowedNodeKeys: readySlots.map((vm) => formatNodeKey('claude_vm', vm.id)),
            nodeTypes: ['claude_vm'],
            model: logBag.model || '',
            modelFamily: inferModelFamily(logBag.model || '', 'anthropic'),
            protocol,
            sessionId: kernelSessionId,
            sessionIdSource: rawSessionId ? 'explicit' : 'generated',
            isEphemeralProbe: false,
            noQueue: false,
            isAdminDiagnostic: panelDiagnostics,
            ...(pinVmId ? { pinNodeKey: formatNodeKey('claude_vm', pinVmId) } : {}),
          },
          { signal: clientAbort.signal },
        )
      } catch (err) {
        if (clientAbort.signal.aborted || err?.name === 'AbortError' || err?.code === 'ABORT_ERR') {
          logBag.final_state = 'cancelled'
          clientAbort.settle()
          return
        }
        if (err instanceof SchedulerUnavailableError || err?.code === 'scheduler_unavailable') {
          stats.errors++
          logBag.error_code = 'scheduler_unavailable'
          logBag.error_message = err?.message || 'Rust scheduler sidecar is unavailable'
          logBag.final_state = 'scheduler_unavailable'
          const rawErr = makeError({
            type: ErrorType.API,
            code: 'scheduler_unavailable',
            message: logBag.error_message,
            status: 503,
          })
          const out = rewriteClient503To429({ status: 503, retryAfterSec: 1, body: rawErr.body }, { panelDiagnostics })
          if (out.retryAfterSec) res.setHeader?.('retry-after', String(out.retryAfterSec))
          return json(res, out.status, out.body)
        }
        const formatted = formatSchedulerError(err)
        const out = rewriteClient503To429(
          { status: formatted.status, body: formatted.body, retryAfterSec: formatted.retryAfterSec },
          { panelDiagnostics },
        )
        stats.errors++
        logBag.error_code = formatted.code
        logBag.error_message = formatted.body?.error?.message || err?.message || 'Scheduler rejected request'
        logBag.final_state = formatted.status === 422 ? 'poison_abort' : 'error'
        if (out.retryAfterSec) res.setHeader?.('retry-after', String(out.retryAfterSec))
        return json(res, out.status, out.body)
      }

      activeLeaseId = acquired?.lease_id || null
      if (acquired?.resolved_pool_id) logBag.resolved_pool_id = acquired.resolved_pool_id

      const selectedVm = readySlots.find((vm) => vm.id === acquired?.selected_node?.node_id) || null
      if (!selectedVm) {
        await releaseActiveLeaseNow({ outcome: 'error' })
        stats.errors++
        logBag.error_code = 'agent_session_slot_unavailable'
        logBag.error_message = 'Selected native_multisession slot is unavailable'
        logBag.final_state = 'error'
        const rawErr = makeError({
          type: ErrorType.OVERLOADED,
          code: logBag.error_code,
          message: logBag.error_message,
          status: 503,
        })
        const out = rewriteClient503To429(rawErr, { panelDiagnostics })
        if (out.retryAfterSec) res.setHeader?.('retry-after', String(out.retryAfterSec))
        return json(res, out.status, out.body)
      }
      const accountId = selectedVm.claude?.account_uuid || selectedVm.account_uuid || selectedVm.id
      logBag.vm_id = selectedVm.id
      logBag.account_id = accountId

      const exec = slotExec(projectRoot, selectedVm)
      const { body: _nestedBody, ...sanitizedBody } = body
      const callAgentHop = () =>
        dispatchAgentSession({
          exec,
          body: { ...sanitizedBody, session_id: kernelSessionId },
          routing,
          signal: clientAbort.signal,
          requestId: logCtx.request_id,
          sessionId: kernelSessionId,
          publicSessionId: sessionId,
          tenantId: tenantPrincipal,
          acceptHeader: req.headers?.accept || '',
          timeoutMs: cfg?.limits?.upstream_timeout_ms || 600_000,
          maxRequestBytes: inboundBodyLimit(routing, cfg?.limits?.max_body_bytes),
          admitCragInference,
          onHeaders: (status, upstreamHeaders) => {
            if (!leaseCommitted && activeLeaseId && (status || 200) < 400) {
              leaseCommitted = true
              commitLeasePromise = Promise.resolve(rt.commitLease?.(activeLeaseId)).catch(() => {})
            }
            if (streamingHeadersSent || responseClosed(res)) return
            streamingHeadersSent = true
            const contentType = upstreamHeaders?.['content-type'] || 'application/x-ndjson; charset=utf-8'
            streamingContentType = contentType
            const headers = corsHeaders(
              {
                'content-type': contentType,
                'cache-control': 'no-cache, no-transform',
                connection: 'keep-alive',
                'x-accel-buffering': 'no',
                'x-claude-code-session-id': sessionId,
                ...(res._kinRequestId ? { 'x-request-id': res._kinRequestId } : {}),
              },
              req,
            )
            res.writeHead(status || 200, headers)
            applySseSocketTuning(res, { tcpNodelay: routing?.inference?.tcp_nodelay !== false })
          },
          onChunk: (chunk) => {
            if (!responseClosed(res)) res.write(chunk)
          },
        })

      let result = await callAgentHop()
      if (
        !clientAbort.signal.aborted &&
        !streamingHeadersSent &&
        !res.headersSent &&
        !result?.committed &&
        isCragLicenseInvalidResult(result)
      ) {
        const retryDelayMs = resolveLicenseInvalidRetryDelayMs({ licenseInvalidRetryDelayMs, routing })
        console.warn(
          `[crag-license] agent_session vm=${selectedVm.id} returned license_invalid; resyncing and retrying once after ${retryDelayMs}ms`,
        )
        try {
          await resyncCragLicense?.({ vm: selectedVm, routing })
        } catch (err) {
          console.warn(
            `[crag-license] agent_session vm=${selectedVm.id} resync failed: ${err?.code || err?.message || err}`,
          )
        }
        const waited = await sleepWithAbort(retryDelayMs, clientAbort.signal)
        if (waited && !clientAbort.signal.aborted && !responseClosed(res)) {
          result = await callAgentHop()
        }
      }

      logBag.upstream_status = result?.status || null
      if (result?.terminalUsage) {
        recordTerminalBilling(result.terminalUsage)
      }

      if (result?.cancelled) {
        await releaseActiveLeaseNow({ outcome: 'aborted' })
        logBag.final_state = 'cancelled'
        clientAbort.settle()
        if (!responseClosed(res) && res.headersSent) res.end()
        return
      }

      if (!result?.ok || !result?.terminalUsage) {
        stats.errors++
        logBag.final_state = 'error'
        const licenseCode = extractCragLicenseCode(result?.body)
        logBag.error_code =
          licenseCode || result?.body?.error?.code || result?.body?.error?.type || 'agent_session_incomplete'
        logBag.error_message = result?.body?.error?.message || 'Agent session ended without a terminal result'
        await releaseActiveLeaseNow({
          outcome: clientAbort.signal.aborted ? 'aborted' : result?.timedOut ? 'timeout' : 'error',
          http_status: Number(result?.status) || 502,
          error_code: logBag.error_code,
          error_signature: String(logBag.error_code || 'agent_session_incomplete').slice(0, 128),
          error_message: String(logBag.error_message || '').slice(0, 300),
        })
        const maskLicense = !panelDiagnostics && isCragLicenseInvalidResult(result)
        if (maskLicense) {
          console.warn(
            `[crag-license] masked agent_session license_invalid for client request=${logCtx.request_id || 'unknown'} vm=${selectedVm.id} raw=${String(logBag.error_message || '').slice(0, 200)}`,
          )
        }
        clientAbort.settle()
        if (!res.headersSent) {
          if (maskLicense) {
            const masked = sanitizeClientLicenseInvalidError(
              { status: result?.status || 403, body: result?.body },
              { panelDiagnostics: false, originalBody: result?.body },
            )
            if (masked.retryAfterSec) res.setHeader?.('retry-after', String(masked.retryAfterSec))
            return json(res, masked.status, masked.body)
          }
          return json(
            res,
            result?.ok ? 502 : result?.status || 502,
            result?.body || {
              type: 'error',
              error: { type: 'api_error', code: logBag.error_code, message: logBag.error_message },
            },
          )
        }
        if (!responseClosed(res)) {
          const errorObj = maskLicense
            ? sanitizeClientLicenseInvalidError(
                { status: 403, body: result?.body },
                { panelDiagnostics: false, originalBody: result?.body },
              ).body.error
            : { type: 'api_error', code: logBag.error_code, message: logBag.error_message }
          const errorFrame = JSON.stringify({ type: 'error', error: errorObj })
          res.write(
            streamingContentType.toLowerCase().includes('text/event-stream')
              ? `event: error\ndata: ${errorFrame}\n\n`
              : `${errorFrame}\n`,
          )
          res.end()
        }
        return
      }

      if (!leaseCommitted && activeLeaseId) {
        leaseCommitted = true
        await rt.commitLease?.(activeLeaseId).catch(() => {})
      }
      await releaseActiveLeaseNow({ outcome: 'ok', http_status: Number(result.status) || 200 })

      logBag.final_state = result.terminalUsage?.isError ? 'error' : 'verified'
      clientAbort.settle()
      if (body.stream === false) {
        res.setHeader?.('x-claude-code-session-id', sessionId)
        return json(res, result.status || 200, result.body)
      }
      if (!responseClosed(res)) res.end()
    } finally {
      await releaseActiveLeaseNow({ outcome: clientAbort.signal.aborted ? 'aborted' : 'error' })
      clientAbort.settle()
      releaseManagedKey(managedKey)
    }
  }

  return { handleAgentSessions }
}
