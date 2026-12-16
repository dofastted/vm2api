/**
 * User protocol: POST /v1/messages/count_tokens and GET /v1/usage.
 * Peek only — never bind/unbind sticky or bill tokens_in.
 */
import crypto from 'node:crypto'
import {
  makeError,
  mapUpstreamError,
  rewriteClient503To429,
  rewritePoolErrorForClient,
  ErrorType,
  ErrorCode,
} from '../core/errors.mjs'
import {
  SchedulerUnavailableError,
  VIRTUAL_POOL_IDS,
  formatNodeKey,
  formatSchedulerError,
} from '../scheduler/scheduler-runtime.mjs'
import { refusalAuditIdentity, requestTrustsInboundDevice, riskPrincipal } from '../core/refusal-guard.mjs'
import { isDbOpen } from '../db/database.mjs'
import { runProtocolIntercept } from './intercept-gate.mjs'
import { readRuntimeJevConfigAsync, resolveRiskReposAsync } from './unified-pre-dispatch.mjs'
import { inboundBodyLimit, readRoutingConfigFile } from '../core/config.mjs'
import { verifyOfficialClaudeCode } from '../identity/official-cc-verifier.mjs'
import {
  claudeCodeOnlyError,
  claudeCodeOnlyFromRouting,
  isClaudeCodeFamilyRequest,
} from '../identity/claude-code-only.mjs'
import { toStandardAnthropicBody } from './anthropic-policy.mjs'
import { relocateThirdPartySystem } from './third-party-system.mjs'
import { foldThirdPartyRoleSystemMessages } from './outbound-attempt.mjs'
import { canOfficialUsage, credentialModeOfVm } from '../oauth/credential-mode.mjs'
import { attachUsageFetchMeta, getUsageCache, getUsageFetchMeta } from '../oauth/usage-cache.mjs'
import { probeAccount } from '../oauth/usage-probe.mjs'
import { isOfficialUsageRateLimited, shouldHopOfficialUsage } from '../oauth/crs-usage-probe.mjs'
import { listQuotaFromHeaders, publicUsageWindow, usageWindowsEmpty } from '../pool/quota-window.mjs'
import { ownerScopeFromRequest, vmMatchesOwnerScope } from '../admin/resource-owner.mjs'
import { isHealthRealBypass } from '../admin/health-probe.mjs'
import { keyAllowsVm, keyScopeFromRequest, resolvePoolAccessForKey, vmPoolDenial } from '../admin/key-scope.mjs'
import { resolveCragGeminiPromptPolicy } from '../gemini/system-prompt.mjs'
import { officialFamilyBodyPassthrough } from '../identity/crs-persona.mjs'
import { isFixedOfficialMode } from '../identity/system-prompt-spec.mjs'
import { requestedPoolIdFromHeaders, resolvePoolSystemPromptPolicy } from './pool-prompt-policy.mjs'
import { keyModelError } from '../admin/key-models.mjs'
import { getVm, listVms } from '../vm/vm-registry.mjs'
import { validateImageDimensions } from './images.mjs'
import { isCodexVm } from '../vm/vm-kind.mjs'
import { summarizeCodexSlot } from '../vm/codex-slot.mjs'
import { detectInboundPlatform } from './platform-detect.mjs'
import { isAntigravityRoutedModel } from '../gemini/model-catalog.mjs'
import { getGeminiPolicyAliasMap } from './gemini-model-policy.mjs'
import { blockedClientError, blockedClientFor } from '../identity/blocked-clients.mjs'
import { resolveInboundIdentity } from '../identity/identity-rewrite.mjs'

export const COUNT_TOKENS_MODES = ['local']
export const DEFAULT_COUNT_TOKENS_MODE = 'local'

/** routing.compatibility.count_tokens — whether the count_tokens entries are served.
 *
 * Default on unless explicitly set to `false` (`routing.compatibility.count_tokens === false`
 * closes both public `/v1/messages/count_tokens` and the panel's per-VM probe with 404).
 */
export function countTokensEnabled(routing) {
  return routing?.compatibility?.count_tokens !== false
}

/** routing.compatibility.count_tokens_mode — always 'local' (legacy modes force local estimation). */
export function countTokensMode(_routing) {
  return DEFAULT_COUNT_TOKENS_MODE
}

export function usageUnsupportedError() {
  return makeError({
    type: ErrorType.INVALID_REQUEST,
    code: ErrorCode.USAGE_UNSUPPORTED,
    message: 'usage 只支持 OAuth / Setup Token 账户，API Key 请用 POST /v1/messages/count_tokens',
    status: 400,
  })
}

export function parseCountTokensBody(inbound = {}) {
  const model = String(inbound.model || inbound.model_id || '').trim()
  const messages = Array.isArray(inbound.messages) ? inbound.messages : null
  if (!model || !messages?.length) {
    return {
      ok: false,
      error: makeError({
        type: ErrorType.INVALID_REQUEST,
        code: ErrorCode.MISSING_FIELD,
        message: 'model 与 messages 必填',
        param: model ? 'messages' : 'model',
        status: 400,
      }),
    }
  }
  const body = { model, messages }
  if (inbound.system != null) body.system = inbound.system
  if (Array.isArray(inbound.tools)) body.tools = inbound.tools
  return { ok: true, body }
}

export function buildUsageView(listed = {}, source = 'extra') {
  return {
    unit: 'percent_used',
    five_hour: publicUsageWindow(
      listed['5h'] || {
        utilization: listed.utilization_5h,
        status: listed.status_5h,
        reset: listed.reset_5h,
      },
    ),
    seven_day: publicUsageWindow(
      listed['7d'] || {
        utilization: listed.utilization_7d,
        status: listed.status_7d,
        reset: listed.reset_7d,
      },
    ),
    source,
  }
}

function pinnedCountTokensVmId(req) {
  if (req?.apiKeyKind !== 'master') return null
  const raw = String(
    req?.headers?.['x-kin-pin-vm'] || req?.headers?.['x-kin-vm-id'] || req?.headers?.['x-kin-vm'] || '',
  ).trim()
  return raw || null
}

export async function peekCurrentAccount({
  poolScheduler,
  stickyRouter,
  req,
  inbound = {},
  model,
  signal,
  usersRepo = null,
  keyScopeOverride = null,
  poolAccess = null,
  schedulerRuntime = null,
} = {}) {
  const detected = detectInboundPlatform(model)
  const platform = detected.ok ? detected.platform : undefined
  const pinVmId = pinnedCountTokensVmId(req)
  const identity = resolveInboundIdentity({ inbound, body: inbound, headers: req?.headers || {} })
  const stickyKey =
    (stickyRouter?.config?.enabled !== false
      ? (platform === 'anthropic' && identity.sessionId && stickyRouter?.canonicalSessionKey?.(identity.sessionId)) ||
        stickyRouter?.extractPoolKey?.(req, inbound, { platform })
      : null) || null
  if (!poolScheduler?.peekAccount) {
    return { ok: false, code: 'no_eligible_accounts' }
  }
  const keyScope = keyScopeOverride || keyScopeFromRequest(req)
  const poolDenial = vmPoolDenial(keyScope)
  if (poolDenial) return { ok: false, code: ErrorCode.VM_POOL_UNAVAILABLE, message: poolDenial.message }
  // Same gate as Messages: a platform-scoped key must not hop to the other platform's VMs.
  if (platform && keyScope.group_type !== 'all' && keyScope.group_type !== platform) {
    return { ok: false, code: ErrorCode.KEY_GROUP_MISMATCH, group_type: keyScope.group_type }
  }
  try {
    return await poolScheduler.peekAccount({
      model,
      stickyKey,
      inboundIdentity: identity,
      signal,
      ownerScope: pinVmId ? { type: 'any' } : ownerScopeFromRequest(req, usersRepo),
      keyScope,
      apiKeyRecord: req?.apiKeyRecord || null,
      apiKeyKind: req?.apiKeyKind || null,
      poolAccess,
      schedulerRuntime,
      ...(pinVmId ? { pinVmId, isAdminDiagnostic: true } : {}),
    })
  } catch (err) {
    if (err instanceof SchedulerUnavailableError || err?.code === 'scheduler_unavailable') {
      return { ok: false, code: 'scheduler_unavailable' }
    }
    throw err
  }
}

/** Same client contract as Messages: Fable gate 429, capacity 529 / pool-wide limit 429 with Retry-After, else 503 (or 429 on non-diagnostic count_tokens). */
function sendPoolFail(res, json, peeked, { panelDiagnostics = true } = {}) {
  const code = peeked?.code || 'no_eligible_accounts'
  if (code === ErrorCode.KEY_GROUP_MISMATCH) {
    const err = makeError({
      type: ErrorType.PERMISSION,
      code,
      message: `此密钥仅可调用 ${peeked.group_type}`,
      status: 403,
    })
    return json(res, 403, err.body)
  }
  if (code === ErrorCode.VM_POOL_UNAVAILABLE) {
    const err = makeError({
      type: ErrorType.PERMISSION,
      code,
      message: peeked?.message || '账号池不可用',
      status: 403,
    })
    return json(res, 403, err.body)
  }
  if (code === ErrorCode.FABLE_REQUIRES_MAX) {
    const mapped = mapUpstreamError(429, { error: { code } })
    return json(res, mapped.status, mapped.body)
  }
  const mapped = rewriteClient503To429(
    rewritePoolErrorForClient(makeError({ type: ErrorType.OVERLOADED, code, message: code, status: 503 })),
    { panelDiagnostics },
  )
  const retryMs = Number(peeked?.retry_after_ms)
  if (mapped.retryAfterSec || retryMs > 0) {
    const secs = retryMs > 0 ? Math.max(1, Math.ceil(retryMs / 1000)) : mapped.retryAfterSec
    res.setHeader?.('retry-after', String(secs))
  }
  return json(res, mapped.status, mapped.body)
}

export function sanitizeThirdPartyCountTokensBody(body, { routing = null, preserveSystem = false } = {}) {
  if (!body || typeof body !== 'object') return body
  let prepared = body
  if (!preserveSystem) {
    const relocated = relocateThirdPartySystem(body, { onlyForeign: false })
    prepared = foldThirdPartyRoleSystemMessages(relocated.moved ? relocated.body : body)
  }
  const standard = toStandardAnthropicBody(prepared, {
    official: false,
    rewriteTools: routing?.compatibility?.tool_name_rewrite !== false,
    preserveToolNames: false,
  })
  const out = { ...standard.body }
  // /v1/messages/count_tokens rejects max_tokens (added by sanitizeAnthropicBody default).
  delete out.max_tokens
  return out
}

function distillContext(
  req,
  inbound,
  {
    effectivePool = null,
    routing: routingArg = null,
    nodeProvider = null,
    official: officialOverride = null,
    allowPassthrough: allowPassthroughOverride = null,
  } = {},
) {
  let routing = routingArg
  if (!routing) {
    try {
      routing = readRoutingConfigFile()
    } catch {
      routing = null
    }
  }
  let official = officialOverride === true
  let allowPassthrough = allowPassthroughOverride === true
  if (typeof officialOverride !== 'boolean') {
    const verdict = verifyOfficialClaudeCode(req?.headers || {}, inbound, {
      routing: routing || {},
      countTokens: true,
    })
    official = verdict.official === true
    allowPassthrough = verdict.allowPassthrough === true
  } else if (typeof allowPassthroughOverride !== 'boolean') {
    allowPassthrough = officialOverride
  }
  const isInternalCall = Boolean(req?.apiKeyKind === 'master' && isHealthRealBypass(req?.headers))
  const normalizedProvider = String(nodeProvider || '')
    .trim()
    .toLowerCase()
  if (normalizedProvider === 'google' || normalizedProvider === 'gemini') {
    const zeroInject = !isInternalCall && resolveCragGeminiPromptPolicy(routing || {}).preset === 'zero'
    return { official, zeroInject }
  }
  const policy = resolvePoolSystemPromptPolicy(effectivePool, routing || {}, { nodeProvider, isInternalCall })
  const fixedOfficial =
    !isInternalCall &&
    isFixedOfficialMode({
      routing: routing || {},
      poolPolicy: policy.applies ? policy : null,
    })
  const effectiveOfficialPassthrough =
    !fixedOfficial &&
    official &&
    allowPassthrough &&
    officialFamilyBodyPassthrough(official, routing || {}) &&
    !(policy.applies && policy.mode !== 'official')
  const zeroInject = effectiveOfficialPassthrough ? false : policy.isZeroInject === true
  return { official, zeroInject }
}

/** Distill, hard regex, refusal cache, and jev. `wait` means the slot is required before a verdict. */
export async function blockCountTokensBeforeHop(req, inbound, deps = {}) {
  const [jev, riskState] = await Promise.all([
    readRuntimeJevConfigAsync(deps.settings || null),
    resolveRiskReposAsync({
      settings: deps.settings || null,
      refusalGuards: deps.refusalGuards || null,
      refusalDevices: deps.refusalDevices || null,
      refusalSessions: deps.refusalSessions || null,
    }),
  ])
  const countTokensChannel =
    req?.apiKeyRecord?.group_type === 'gemini' ||
    isAntigravityRoutedModel(inbound?.model, { aliasMap: getGeminiPolicyAliasMap() })
      ? 'gemini'
      : detectInboundPlatform(inbound?.model).platform || 'anthropic'
  const decision = await runProtocolIntercept({
    inbound,
    body: inbound,
    headers: req?.headers,
    apiKeyId: req?.apiKeyRecord?.id || '',
    identity: refusalAuditIdentity({
      inbound: deps.rawInbound || inbound,
      body: inbound,
      headers: req?.headers,
      principal: riskPrincipal(req),
      trustDevice: requestTrustsInboundDevice(req),
    }),
    channel: countTokensChannel,
    ...distillContext(req, inbound, {
      effectivePool: deps.effectivePool || null,
      routing: deps.routing || null,
      nodeProvider: deps.nodeProvider || null,
      official: deps.official,
      allowPassthrough: deps.allowPassthrough,
    }),
    distillRules: deps.cfg?.distill,
    policy: riskState.policy,
    jev,
    poolJevProfile: deps.effectivePool?.jev_profile || req?.poolJevProfile || req?.apiKeyRecord?.jev_profile || null,
    repo: riskState.repo,
    devices: riskState.devices,
    sessions: riskState.sessions,
    account: deps.account || null,
  })
  return { error: decision?.action === 'block' ? decision.error : null, wait: decision.wait === true }
}

function isCjkCodePoint(cp) {
  return (
    (cp >= 0x2e80 && cp <= 0x9fff) ||
    (cp >= 0xac00 && cp <= 0xd7af) ||
    (cp >= 0xf900 && cp <= 0xfaff) ||
    (cp >= 0xfe30 && cp <= 0xfe4f) ||
    (cp >= 0x20000 && cp <= 0x2fa1f)
  )
}

export function estimateCalibratedTextTokens(text) {
  const s = String(text || '')
  if (!s) return 0
  let cjk = 0
  let nonCjk = 0
  for (const ch of s) {
    const cp = ch.codePointAt(0)
    if (isCjkCodePoint(cp)) cjk += 1
    else nonCjk += 1
  }
  return Math.ceil(cjk * 1.5 + nonCjk / 3.5)
}

function estimateInjectedPromptTokens(text) {
  const s = String(text || '')
  if (!s) return 0
  for (const ch of s) {
    if (isCjkCodePoint(ch.codePointAt(0))) {
      return estimateCalibratedTextTokens(s)
    }
  }
  return Math.floor(s.length / 4)
}

export function estimateCountTokensLocally(body = {}, { isGemini = false } = {}) {
  const mediaTokens = isGemini ? 258 : 1600
  let total = 0

  const addSystem = (sys) => {
    if (typeof sys === 'string') {
      if (sys.trim()) total += estimateCalibratedTextTokens(sys) + 4
      return
    }
    if (!Array.isArray(sys)) return
    for (const block of sys) {
      const text = typeof block === 'string' ? block : typeof block?.text === 'string' ? block.text : ''
      if (text.trim()) total += estimateCalibratedTextTokens(text) + 4
    }
  }

  const addContent = (content) => {
    if (typeof content === 'string') {
      total += estimateCalibratedTextTokens(content)
      return
    }
    if (!Array.isArray(content)) return
    for (const block of content) {
      if (typeof block === 'string') {
        total += estimateCalibratedTextTokens(block)
      } else if (block && typeof block === 'object') {
        if (typeof block.text === 'string') total += estimateCalibratedTextTokens(block.text)
        if (typeof block.thinking === 'string') total += estimateCalibratedTextTokens(block.thinking)
        if (block.type === 'tool_use') {
          total += estimateCalibratedTextTokens(block.name)
          if (block.input != null) {
            try {
              total += estimateCalibratedTextTokens(JSON.stringify(block.input))
            } catch {}
          }
          total += 16
        } else if (block.type === 'tool_result') {
          addContent(block.content)
          total += 12
        } else if (block.type === 'image' || block.type === 'document') {
          total += mediaTokens
        }
      }
    }
  }

  addSystem(body?.system)
  if (Array.isArray(body?.tools) && body.tools.length > 0) {
    total += 16
    for (const tool of body.tools) {
      if (!tool || typeof tool !== 'object') continue
      total += estimateCalibratedTextTokens(tool.name)
      total += estimateCalibratedTextTokens(tool.description)
      if (tool.input_schema != null) {
        try {
          total += estimateCalibratedTextTokens(JSON.stringify(tool.input_schema))
        } catch {}
      }
      total += 16
    }
  }
  const messages = Array.isArray(body?.messages) ? body.messages : []
  for (const msg of messages) {
    if (!msg || typeof msg !== 'object') continue
    total += 4
    addContent(msg.content)
  }
  if (messages.length > 0) total += 3
  return Math.max(1, total)
}

export function estimateGeminiCountTokens(body = {}) {
  return estimateCountTokensLocally(body, { isGemini: true })
}

function collectSystemBlockTexts(sys) {
  if (typeof sys === 'string') return sys.trim() ? [sys.trim()] : []
  if (!Array.isArray(sys)) return []
  const out = []
  for (const b of sys) {
    const t = typeof b === 'string' ? b : typeof b?.text === 'string' ? b.text : ''
    if (t.trim()) out.push(t.trim())
  }
  return out
}

function isOfficialCountTokensSystemText(trimmed) {
  const lower = trimmed.toLowerCase()
  return (
    lower.startsWith('x-anthropic-billing-header:') ||
    trimmed.startsWith('You are Claude Code, Anthropic') ||
    trimmed === "You are a Claude agent, built on Anthropic's Claude Agent SDK." ||
    trimmed.startsWith('x-anthropic-cli') ||
    trimmed.includes('Agent SDK')
  )
}

export function calibrateUpstreamCountTokens(upstreamTokens, inboundBody, outboundBody) {
  const upstream = Number(upstreamTokens)
  if (!Number.isFinite(upstream) || upstream <= 0) return 0
  if (!outboundBody || outboundBody === inboundBody) return upstream

  const inboundSysTexts = new Set(collectSystemBlockTexts(inboundBody?.system))
  const outboundSysTexts = collectSystemBlockTexts(outboundBody?.system)

  let injected = 0
  let replacedOfficial = 0

  for (const text of outboundSysTexts) {
    if (inboundSysTexts.has(text)) continue
    if (text.toLowerCase().startsWith('x-anthropic-billing-header:')) {
      injected += Math.max(3, estimateInjectedPromptTokens(text))
    } else if (isOfficialCountTokensSystemText(text)) {
      injected += estimateInjectedPromptTokens(text)
    } else {
      injected += estimateCalibratedTextTokens(text)
    }
  }

  for (const text of inboundSysTexts) {
    if (!outboundSysTexts.includes(text) && isOfficialCountTokensSystemText(text)) {
      replacedOfficial += text.toLowerCase().startsWith('x-anthropic-billing-header:')
        ? Math.max(3, estimateInjectedPromptTokens(text))
        : estimateInjectedPromptTokens(text)
    }
  }

  // Account for injected `role: "system"` messages not in inbound
  const inSysRole = new Set(
    (Array.isArray(inboundBody?.messages) ? inboundBody.messages : [])
      .filter((m) => m?.role === 'system' || m?.role === 'developer')
      .map((m) => (typeof m.content === 'string' ? m.content.trim() : ''))
      .filter(Boolean),
  )
  for (const msg of Array.isArray(outboundBody?.messages) ? outboundBody.messages : []) {
    if (msg?.role !== 'system') continue
    const text = typeof msg.content === 'string' ? msg.content.trim() : ''
    if (text && !inSysRole.has(text) && !inboundSysTexts.has(text)) {
      injected += estimateCalibratedTextTokens(text)
    }
  }

  // Account for `mcp__` prefix rewrites added to third-party tool definitions
  const inMcpCount = (Array.isArray(inboundBody?.tools) ? inboundBody.tools : []).filter((t) =>
    String(t?.name || '').startsWith('mcp__'),
  ).length
  const outMcpCount = (Array.isArray(outboundBody?.tools) ? outboundBody.tools : []).filter((t) =>
    String(t?.name || '').startsWith('mcp__'),
  ).length
  const addedPrefixes = Math.max(0, outMcpCount - inMcpCount)
  injected += addedPrefixes * 2

  const netOverhead = Math.max(0, injected - replacedOfficial)
  if (netOverhead === 0) return upstream
  const inboundEst = estimateCountTokensLocally(inboundBody)
  const floor = Math.min(upstream, Math.max(1, Math.floor((inboundEst * 6) / 10)))
  return Math.min(upstream, Math.max(floor, upstream - netOverhead))
}

export async function handleUserCountTokens(req, res, deps) {
  const json = (...args) => deps.json(...args)
  const authFn = typeof deps.requireAuthAsync === 'function' ? deps.requireAuthAsync : deps.requireAuth
  if (!(await authFn(req, res))) return
  const routing =
    typeof deps.getRoutingConfig === 'function'
      ? deps.getRoutingConfig()
      : typeof deps.getRouting === 'function'
        ? deps.getRouting()
        : null
  let inbound
  try {
    inbound = await deps.readBody(req, inboundBodyLimit(routing, deps.cfg.limits.max_body_bytes))
  } catch (error) {
    if (error?.body?.error) return json(res, error.status || 400, error.body)
    return json(
      res,
      400,
      makeError({
        type: ErrorType.INVALID_REQUEST,
        code: ErrorCode.INVALID_JSON,
        message: String(error?.message || error),
        status: 400,
      }).body,
    )
  }
  const parsed = parseCountTokensBody(inbound)
  if (!parsed.ok) return json(res, parsed.error.status, parsed.error.body)
  const modelDenied = keyModelError(req, parsed.body.model, { anthropic: true })
  if (modelDenied) return json(res, modelDenied.status, modelDenied.body)

  const requestedPoolId = requestedPoolIdFromHeaders(req?.headers || {})
  const keyRec = req?.apiKeyRecord || null
  const explicitPoolIntent =
    Boolean(requestedPoolId) ||
    keyRec?.pool_binding_mode === 'strict_pool' ||
    Boolean(keyRec?.default_pool_id) ||
    (Array.isArray(keyRec?.allowed_pool_ids) && keyRec.allowed_pool_ids.length > 0)
  const detectedModelPlatform = detectInboundPlatform(parsed.body.model).platform
  const isGeminiCountTokens =
    isAntigravityRoutedModel(parsed.body.model, { aliasMap: getGeminiPolicyAliasMap() }) ||
    (req?.apiKeyKind === 'managed' && keyRec?.group_type === 'gemini' && detectedModelPlatform !== 'anthropic')

  if (isGeminiCountTokens) {
    const ownerScope = ownerScopeFromRequest(req, deps.apiKeyStore?.users || null)
    let geminiEnvs = Array.isArray(deps.geminiEnvs) ? deps.geminiEnvs : null
    if (!geminiEnvs && typeof deps.geminiScheduler?.catalog === 'function' && explicitPoolIntent) {
      try {
        const cat = await deps.geminiScheduler.catalog({ ownerScope, includeUnschedulable: true })
        if (Array.isArray(cat?.accounts)) geminiEnvs = cat.accounts
      } catch {}
    }
    let gemPoolAccess = null
    if (deps.poolsRepo || isDbOpen() || explicitPoolIntent) {
      gemPoolAccess = resolvePoolAccessForKey({
        key: keyRec,
        apiKeyKind: req?.apiKeyKind || null,
        requestedPoolId,
        model: parsed.body.model,
        poolsRepo: deps.poolsRepo || null,
        geminiEnvs,
        ownerScope,
      })
      if (!gemPoolAccess.ok) {
        const err = makeError({
          type: ErrorType.PERMISSION,
          code: gemPoolAccess.code || 'pool_unavailable',
          message: gemPoolAccess.message || '分组池不可用',
          status: gemPoolAccess.status || 403,
        })
        return json(res, gemPoolAccess.status || 403, err.body)
      }
    }
    const keyScope = keyScopeFromRequest(req)
    const poolGrantsGemini =
      gemPoolAccess && !gemPoolAccess.legacy && (gemPoolAccess.allowedGeminiEnvIds?.length || 0) > 0
    if (
      req?.apiKeyKind === 'managed' &&
      keyScope.group_type !== 'gemini' &&
      keyScope.group_type !== 'all' &&
      !poolGrantsGemini
    ) {
      return sendPoolFail(res, json, { code: ErrorCode.KEY_GROUP_MISMATCH, group_type: keyScope.group_type })
    }
    const gate = await blockCountTokensBeforeHop(req, parsed.body, {
      ...deps,
      rawInbound: inbound,
      effectivePool: gemPoolAccess?.effectivePool || null,
      routing,
      nodeProvider: 'google',
      official: false,
    })
    if (gate?.error) {
      if (gate.error.retryAfterSec) res.setHeader?.('retry-after', String(gate.error.retryAfterSec))
      return json(res, gate.error.status, gate.error.body)
    }
    return json(res, 200, { input_tokens: estimateGeminiCountTokens(parsed.body) })
  }

  const nonGeminiKeyScope = keyScopeFromRequest(req)
  const targetPlatform = detectedModelPlatform || 'anthropic'
  if (
    req?.apiKeyKind === 'managed' &&
    nonGeminiKeyScope.group_type !== 'all' &&
    nonGeminiKeyScope.group_type !== targetPlatform
  ) {
    return sendPoolFail(res, json, {
      code: ErrorCode.KEY_GROUP_MISMATCH,
      group_type: nonGeminiKeyScope.group_type,
    })
  }
  const ccVerdict =
    targetPlatform === 'anthropic'
      ? verifyOfficialClaudeCode(req?.headers || {}, inbound, { routing: routing || {}, countTokens: true })
      : { official: false, allowPassthrough: false }
  const officialTraffic = ccVerdict.official === true
  const allowOfficialPassthrough = ccVerdict.allowPassthrough === true
  const panelDiagnostics = Boolean(pinnedCountTokensVmId(req))
  if (
    claudeCodeOnlyFromRouting(routing) &&
    !panelDiagnostics &&
    targetPlatform === 'anthropic' &&
    !isClaudeCodeFamilyRequest(req?.headers || {}, inbound, { routing, countTokens: true })
  ) {
    const err = claudeCodeOnlyError()
    return json(res, err.status, err.body)
  }
  const blockedClient = !panelDiagnostics && targetPlatform === 'anthropic' ? blockedClientFor(inbound, routing) : null
  if (blockedClient) {
    const err = blockedClientError(blockedClient)
    return json(res, err.status, err.body)
  }
  if (targetPlatform === 'anthropic') {
    try {
      validateImageDimensions(parsed.body)
    } catch (error) {
      if (!error.body?.error) throw error
      return json(res, error.status, error.body)
    }
  }
  let poolAccess = null
  if (deps.poolsRepo || isDbOpen() || explicitPoolIntent) {
    const poolScheduler = typeof deps.getPoolScheduler === 'function' ? deps.getPoolScheduler() : deps.poolScheduler
    const projectRoot = deps.projectRoot || deps.cfg?.paths?.project || poolScheduler?.projectRoot || null
    let vms = Array.isArray(deps.vms) ? deps.vms : null
    if (!vms && projectRoot) {
      try {
        const listed = listVms(projectRoot)
        if (Array.isArray(listed)) vms = listed
      } catch {}
    }
    poolAccess = resolvePoolAccessForKey({
      key: keyRec,
      apiKeyKind: req?.apiKeyKind || null,
      requestedPoolId,
      model: parsed.body.model,
      poolsRepo: deps.poolsRepo || null,
      vms,
      ownerScope: ownerScopeFromRequest(req, deps.apiKeyStore?.users || null),
    })
    if (!poolAccess.ok) {
      const err = makeError({
        type: ErrorType.PERMISSION,
        code: poolAccess.code || 'pool_unavailable',
        message: poolAccess.message || '分组池不可用',
        status: poolAccess.status || 403,
      })
      return json(res, poolAccess.status || 403, err.body)
    }
  }
  const effectivePool = poolAccess?.effectivePool || null
  const gate = await blockCountTokensBeforeHop(req, parsed.body, {
    ...deps,
    rawInbound: inbound,
    effectivePool,
    routing,
    nodeProvider: targetPlatform,
    official: officialTraffic,
    allowPassthrough: allowOfficialPassthrough,
  })
  if (gate?.error) {
    if (gate.error.retryAfterSec) res.setHeader?.('retry-after', String(gate.error.retryAfterSec))
    return json(res, gate.error.status, gate.error.body)
  }
  // Always short-circuit locally after governance gates (never peek slots, bind sticky, or dial upstream).
  return json(res, 200, {
    input_tokens: estimateCountTokensLocally(parsed.body, { isGemini: targetPlatform === 'gemini' }),
  })
}

export async function resolveUsageWindows({
  accountQuota,
  accountId,
  vmId,
  exec,
  vm,
  usageCache,
  probe = probeAccount,
} = {}) {
  const acc =
    accountQuota?.repo?.get?.(accountId) || accountQuota?.ensure?.({ account_id: accountId, vm_id: vmId }) || null
  let listed = listQuotaFromHeaders(acc?.unified || {})
  let source = 'extra'
  if (!usageWindowsEmpty(listed)) return { listed, source }
  if (!shouldHopOfficialUsage(acc?.unified, { hop: true })) return { listed, source }
  const cache = usageCache || getUsageCache()
  let result
  try {
    result = await cache.load(accountId, async () => {
      const startedAt = Date.now()
      const resetGenerations = accountQuota?.resetGenerations?.(accountId) || null
      const probed = await probe({ exec, vm, includeFable: false })
      return attachUsageFetchMeta(probed, { startedAt, resetGenerations })
    })
  } catch {
    return { listed, source }
  }
  if (!result || isOfficialUsageRateLimited(result)) return { listed, source }
  try {
    const fetchMeta = getUsageFetchMeta(result)
    accountQuota?.ingestOAuthUsage?.(accountId, result, {
      ...(fetchMeta?.startedAt != null ? { startedAt: fetchMeta.startedAt } : {}),
      ...(fetchMeta?.resetGenerations ? { resetGenerations: fetchMeta.resetGenerations } : {}),
    })
  } catch {}
  const next = accountQuota?.repo?.get?.(accountId) || acc
  listed = listQuotaFromHeaders(next?.unified || {})
  source = 'oauth-usage'
  return { listed, source }
}

const USAGE_PLATFORMS = {
  claude: 'anthropic',
  anthropic: 'anthropic',
  cc: 'anthropic',
  openai: 'openai',
  codex: 'openai',
  gpt: 'openai',
  cx: 'openai',
}

export function usagePlatformOf(req) {
  let raw = ''
  try {
    raw = new URL(req?.url || '/', 'http://localhost').searchParams.get('platform') || ''
  } catch {
    raw = ''
  }
  const key = raw.trim().toLowerCase()
  if (!key) return { ok: true, platform: null }
  const platform = USAGE_PLATFORMS[key]
  return platform ? { ok: true, platform } : { ok: false }
}

async function peekCodexUsageVm({
  schedulerRuntime,
  stickyRouter,
  req,
  ownerScope,
  keyScope,
  poolAccess = null,
  projectRoot = null,
} = {}) {
  if (!projectRoot) return { ok: false, code: 'no_eligible_accounts' }
  if (!schedulerRuntime || typeof schedulerRuntime.explainDispatch !== 'function') {
    return { ok: false, code: 'scheduler_unavailable' }
  }
  const identity = resolveInboundIdentity({ inbound: {}, body: {}, headers: req?.headers || {} })
  const stickyKey = stickyRouter?.extractPoolKey?.(req, {}, { platform: 'openai' }) || null
  const originPoolId =
    poolAccess?.originPool?.id || poolAccess?.effectivePool?.id || keyScope?.vm_pool_id || VIRTUAL_POOL_IDS.codex
  const isManagedPool = Boolean(poolAccess && poolAccess.legacy === false)
  const allowedNodeKeys =
    !isManagedPool && Array.isArray(keyScope?.allowed_vms) && keyScope.allowed_vms.length > 0
      ? keyScope.allowed_vms.map((id) => formatNodeKey('codex_vm', id))
      : undefined
  let explainRes
  try {
    explainRes = await schedulerRuntime.explainDispatch({
      requestId: `usage_codex_${crypto.randomBytes(6).toString('hex')}`,
      originPoolId,
      apiKeyRecord: req?.apiKeyRecord || null,
      apiKeyKind: req?.apiKeyKind || null,
      poolAccess,
      ownerScope,
      allowedNodeKeys,
      nodeTypes: ['codex_vm'],
      model: '',
      modelFamily: 'openai',
      protocol: 'openai.responses',
      machineId: identity.machineId || null,
      sessionId: identity.sessionId || (stickyKey ? String(stickyKey) : crypto.randomUUID()),
      isEphemeralProbe: true,
      noQueue: true,
    })
  } catch (err) {
    if (err instanceof SchedulerUnavailableError || err?.code === 'scheduler_unavailable') {
      return { ok: false, code: 'scheduler_unavailable' }
    }
    return { ok: false, code: formatSchedulerError(err).code || 'no_eligible_accounts' }
  }
  if (!explainRes?.ok || !explainRes.selected_node?.node_id) {
    return { ok: false, code: explainRes?.error_code || 'no_eligible_accounts' }
  }
  const vm = getVm(projectRoot, explainRes.selected_node.node_id)
  if (!vm || !isCodexVm(vm)) {
    return { ok: false, code: 'no_eligible_accounts' }
  }
  return { ok: true, vm }
}

/** The account the scheduler would pick next. Claude first, then Codex; `platform` narrows to one. */
export async function handleUserUsage(req, res, deps) {
  const json = (...args) => deps.json(...args)
  const authFn = typeof deps.requireAuthAsync === 'function' ? deps.requireAuthAsync : deps.requireAuth
  if (!(await authFn(req, res))) return
  const wanted = usagePlatformOf(req)
  if (!wanted.ok) {
    const err = makeError({
      type: ErrorType.INVALID_REQUEST,
      code: 'invalid_platform',
      message: 'platform 只能是 claude 或 openai',
      param: 'platform',
      status: 400,
    })
    return json(res, err.status, err.body)
  }
  const keyScope = keyScopeFromRequest(req)
  if (wanted.platform && keyScope.group_type !== 'all' && keyScope.group_type !== wanted.platform) {
    return sendPoolFail(res, json, { code: ErrorCode.KEY_GROUP_MISMATCH, group_type: keyScope.group_type })
  }
  const poolScheduler = typeof deps.getPoolScheduler === 'function' ? deps.getPoolScheduler() : deps.poolScheduler
  const schedulerRuntime =
    (typeof deps.getSchedulerRuntime === 'function' ? deps.getSchedulerRuntime() : deps.schedulerRuntime) ||
    poolScheduler?.schedulerRuntime ||
    null
  const projectRoot = deps.projectRoot || deps.cfg?.paths?.project || poolScheduler?.projectRoot || null
  const ownerScope = ownerScopeFromRequest(req, deps.apiKeyStore?.users || null)

  const keyRec = req?.apiKeyRecord || null
  const requestedPoolId = requestedPoolIdFromHeaders(req?.headers || {})
  const explicitPoolIntent = Boolean(
    requestedPoolId ||
      keyRec?.pool_binding_mode === 'strict_pool' ||
      keyRec?.default_pool_id ||
      (Array.isArray(keyRec?.allowed_pool_ids) && keyRec.allowed_pool_ids.length > 0),
  )
  let poolAccess = null
  if (deps.poolsRepo || isDbOpen() || explicitPoolIntent) {
    let vms = Array.isArray(deps.vms) ? deps.vms : null
    if (!vms && projectRoot) {
      try {
        const listed = listVms(projectRoot)
        if (Array.isArray(listed)) vms = listed
      } catch {}
    }
    poolAccess = resolvePoolAccessForKey({
      key: keyRec,
      apiKeyKind: req?.apiKeyKind || null,
      requestedPoolId,
      poolsRepo: deps.poolsRepo || null,
      vms,
      ownerScope,
    })
    if (
      !poolAccess.ok &&
      poolAccess.reason === 'missing' &&
      !explicitPoolIntent &&
      keyScope.vm_pool_id &&
      !keyScope.vm_pool_error
    ) {
      poolAccess = { ok: true, legacy: true, effectivePool: null }
    }
    if (!poolAccess.ok) {
      if (!explicitPoolIntent) {
        const legacyDenial = vmPoolDenial(keyScope)
        if (legacyDenial) {
          return sendPoolFail(res, json, { code: ErrorCode.VM_POOL_UNAVAILABLE, message: legacyDenial.message })
        }
      }
      const err = makeError({
        type: ErrorType.PERMISSION,
        code: poolAccess.code || 'pool_unavailable',
        message: poolAccess.message || '分组池不可用',
        status: poolAccess.status || 403,
      })
      return json(res, poolAccess.status || 403, err.body)
    }
  }
  const effectivePool = poolAccess?.effectivePool || null
  const poolKeyScopeOverride =
    poolAccess && !poolAccess.legacy && effectivePool
      ? {
          ...keyScope,
          vm_pool_id: effectivePool.id,
          vm_pool_error: null,
          allowed_vms: poolAccess.allowedVmIds || [],
        }
      : null
  if (!poolKeyScopeOverride) {
    const poolDenial = vmPoolDenial(keyScope)
    if (poolDenial) {
      return sendPoolFail(res, json, { code: ErrorCode.VM_POOL_UNAVAILABLE, message: poolDenial.message })
    }
  }

  let peeked = null
  if (wanted.platform !== 'openai') {
    peeked = await peekCurrentAccount({
      poolScheduler,
      stickyRouter: deps.stickyRouter,
      req,
      inbound: {},
      usersRepo: deps.apiKeyStore?.users || null,
      keyScopeOverride: poolKeyScopeOverride,
      poolAccess,
      schedulerRuntime,
    })
    if (peeked.ok && !isCodexVm(peeked.vm)) {
      if (!canOfficialUsage(credentialModeOfVm(peeked.vm))) {
        const err = usageUnsupportedError()
        return json(res, err.status, err.body)
      }
      const { listed, source } = await resolveUsageWindows({
        accountQuota: deps.accountQuota,
        accountId: peeked.accountId,
        vmId: peeked.vmId,
        exec: peeked.exec,
        vm: peeked.vm,
        usageCache: deps.usageCache,
        probe: deps.probeAccount,
      })
      return json(res, 200, { ...buildUsageView(listed, source), platform: 'anthropic' })
    }
  }
  let codexPeek = null
  if (wanted.platform !== 'anthropic') {
    codexPeek = await peekCodexUsageVm({
      schedulerRuntime,
      stickyRouter: deps.stickyRouter,
      req,
      ownerScope,
      keyScope,
      poolAccess,
      projectRoot,
    })
    if (codexPeek.ok) {
      const quota = summarizeCodexSlot(projectRoot, codexPeek.vm).usage?.quota || {}
      return json(res, 200, { ...buildUsageView(quota, 'codex'), platform: 'openai' })
    }
  }
  if (wanted.platform === 'openai') {
    return sendPoolFail(res, json, codexPeek || { code: 'no_eligible_accounts' })
  }
  const failReason = (peeked && !peeked.ok && peeked.code !== 'no_eligible_accounts' && peeked) ||
    (codexPeek && !codexPeek.ok && codexPeek.code !== 'no_eligible_accounts' && codexPeek) ||
    (peeked && !peeked.ok && peeked) ||
    codexPeek || { code: 'no_eligible_accounts' }
  return sendPoolFail(res, json, failReason)
}
