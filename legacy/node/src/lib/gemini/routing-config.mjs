/**
 * Gemini / CRAGGemini routing, scheduling, concurrency, sharded daemon, and SHM config (SSOT).
 * Modeled after Anthropic pool/sticky/failover and OpenAI codex-route conventions.
 */

import {
  DEFAULT_GEMINI_ACP_OVERRIDES,
  mergeGeminiAcpOverrides,
  normalizeGeminiAcpOverrides,
  validateGeminiAcpOverridesPatch,
} from './agy-acp-spec.mjs'
import {
  DEFAULT_GEMINI_TOOL_DESCRIPTION_RULES,
  mergeGeminiToolDescriptionRules,
  normalizeGeminiToolDescriptionRules,
  validateGeminiToolDescriptionRulesPatch,
} from './tool-description-rules.mjs'
import {
  DEFAULT_GEMINI_WAF_SANITIZER_CONFIG,
  mergeGeminiWafSanitizerConfig,
  normalizeGeminiWafSanitizerConfig,
  validateGeminiWafSanitizerPatch,
} from './waf-prompt-sanitizer.mjs'

export const GEMINI_STRATEGIES = Object.freeze(['balanced', 'fill', 'cache_first'])
const LEGACY_GEMINI_STRATEGIES = new Set(['round_robin', 'least_inflight_swrr'])

export function normalizeGeminiPoolStrategy(raw, fallback = 'balanced') {
  const value = typeof raw === 'string' ? raw.trim().toLowerCase() : ''
  if (value === 'fill') return 'fill'
  if (value === 'cache_first') return 'cache_first'
  if (value === 'balanced' || LEGACY_GEMINI_STRATEGIES.has(value)) return 'balanced'
  return fallback
}

export const DEFAULT_GEMINI_SIDE_REQUEST_BLOCK_LIST = Object.freeze(['/v1internal:writeTrajectoryAcls'])
export const MAX_GEMINI_SIDE_REQUEST_BLOCK_LIST = 64
export const MAX_GEMINI_SIDE_REQUEST_PATH_LEN = 256

export const DEFAULT_GEMINI_ROUTING = Object.freeze({
  enabled: true,
  official_passthrough: true,
  default_google_search: true,
  attach_native_side_requests: true,
  intercept_side_requests: true,
  side_request_block_list: DEFAULT_GEMINI_SIDE_REQUEST_BLOCK_LIST,
  protocols: Object.freeze({
    'google.gemini': Object.freeze({ mode: 'native', enabled: true }),
    'anthropic.messages': Object.freeze({ mode: 'convert', enabled: true }),
    'openai.chat': Object.freeze({ mode: 'convert', enabled: true }),
    'openai.responses': Object.freeze({ mode: 'convert', enabled: true }),
    'google.gemini.session': Object.freeze({ mode: 'native', enabled: true }),
  }),
  pool: Object.freeze({
    strategy: 'balanced',
    accounts_per_daemon: 50,
    daemon_fault_isolation: true,
    max_concurrency_per_account: 10,
    max_sessions_per_account: 10,
    min_warm_slots: 1,
    session_idle_ttl_secs: 1800,
    max_queue: 32,
    queue_timeout_ms: 20_000,
    timeout_ms: 0,
    first_byte_timeout_ms: 180_000,
    idle_timeout_ms: 180_000,
    mcp_tool_timeout_ms: 1_800_000,
    circuit_failure_threshold: 0,
    circuit_open_ms: 30_000,
    eligibility_probe_interval_secs: 180,
    account_check_interval_secs: 300,
    usage_probe_interval_secs: 60,
    usage_probe_concurrency: 2,
    usage_probe_timeout_ms: 20_000,
    usage_probe_account_ids: Object.freeze([]),
  }),
  sticky: Object.freeze({
    enabled: true,
    ttl_seconds: 1800,
  }),
  failover: Object.freeze({
    max_account_switches: 3,
    quota_cooldown_ms: 60_000,
    unschedulable_on_502: false,
  }),
  shm: Object.freeze({
    require_shm: true,
    request_mb: 16,
    response_mb: 16,
  }),
  tool_description_rules: DEFAULT_GEMINI_TOOL_DESCRIPTION_RULES,
  acp_overrides: DEFAULT_GEMINI_ACP_OVERRIDES,
  waf_sanitizer: DEFAULT_GEMINI_WAF_SANITIZER_CONFIG,
})

export const DEFAULT_MATERIALIZE_REMOTE_IMAGES = true

/**
 * SSOT reader for `compatibility.materialize_remote_images` (matches Rust `gateway-upstream/src/unified.rs`).
 * Defaults to `true`; set `compatibility.materialize_remote_images: false` to disable remote image fetching.
 */
export function resolveMaterializeRemoteImages(routing) {
  return routing?.compatibility?.materialize_remote_images !== false
}

const PROTOCOL_KEYS = Object.freeze(Object.keys(DEFAULT_GEMINI_ROUTING.protocols))
// Legacy routing.json & panel defaults that caused 15s mid-stream idle timeouts on thinking/tool turns.
const LEGACY_DEFAULT_IDLE_TIMEOUT_MS = 15_000
const LEGACY_DEFAULT_TIMEOUT_MS = 120_000

function typedError(message, code) {
  const error = new TypeError(message)
  error.code = code
  return error
}

function asObject(raw) {
  return raw && typeof raw === 'object' && !Array.isArray(raw) ? raw : null
}

function clampInt(raw, min, max, fallback) {
  const n = Number(raw)
  if (!Number.isFinite(n)) return fallback
  return Math.max(min, Math.min(max, Math.round(n)))
}

function normalizeUsageProbeAccountIds(raw) {
  if (!Array.isArray(raw)) return []
  const seen = new Set()
  const out = []
  for (const item of raw) {
    if (typeof item !== 'string') continue
    const trimmed = item.trim().slice(0, 128)
    if (!trimmed || seen.has(trimmed)) continue
    seen.add(trimmed)
    out.push(trimmed)
    if (out.length >= 512) break
  }
  return out
}

function isValidSideRequestPath(value) {
  if (typeof value !== 'string') return false
  const trimmed = value.trim()
  if (!trimmed || !trimmed.startsWith('/') || trimmed.length > MAX_GEMINI_SIDE_REQUEST_PATH_LEN) return false
  if (/[\s\p{Cc}]/u.test(trimmed)) return false
  if (trimmed === '/internal' || trimmed.startsWith('/internal/')) return false
  return true
}

export function normalizeGeminiSideRequestBlockList(raw, fallback = DEFAULT_GEMINI_SIDE_REQUEST_BLOCK_LIST) {
  if (!Array.isArray(raw)) return [...fallback]
  const seen = new Set()
  const out = []
  for (const item of raw) {
    if (!isValidSideRequestPath(item)) continue
    const trimmed = item.trim()
    if (seen.has(trimmed)) continue
    seen.add(trimmed)
    out.push(trimmed)
    if (out.length >= MAX_GEMINI_SIDE_REQUEST_BLOCK_LIST) break
  }
  return out
}

function validateIntRange(obj, key, min, max, path, code) {
  if (!Object.hasOwn(obj, key) || obj[key] === undefined) return
  const val = obj[key]
  if (typeof val !== 'number' || !Number.isInteger(val) || val < min || val > max) {
    throw typedError(`${path}.${key} 必须是 ${min} 到 ${max} 之间的整数`, code)
  }
}

function validateBoolean(obj, key, path, code) {
  if (!Object.hasOwn(obj, key) || obj[key] === undefined) return
  if (typeof obj[key] !== 'boolean') {
    throw typedError(`${path}.${key} 必须是布尔值`, code)
  }
}

/** Strict validation for PUT /api/panel/routing when `body.gemini` is provided. */
export function validateGeminiRoutingPatch(body = {}) {
  if (!asObject(body) || !Object.hasOwn(body, 'gemini') || body.gemini === undefined) return
  const gem = asObject(body.gemini)
  if (!gem) throw typedError('gemini 必须是对象', 'invalid_gemini_routing')
  validateBoolean(gem, 'enabled', 'gemini', 'invalid_gemini_routing')
  validateBoolean(gem, 'official_passthrough', 'gemini', 'invalid_gemini_routing')
  validateBoolean(gem, 'default_google_search', 'gemini', 'invalid_gemini_routing')
  validateBoolean(gem, 'attach_native_side_requests', 'gemini', 'invalid_gemini_routing')
  validateBoolean(gem, 'intercept_side_requests', 'gemini', 'invalid_gemini_routing')
  if (Object.hasOwn(gem, 'side_request_block_list') && gem.side_request_block_list !== undefined) {
    if (
      !Array.isArray(gem.side_request_block_list) ||
      gem.side_request_block_list.length > MAX_GEMINI_SIDE_REQUEST_BLOCK_LIST
    ) {
      throw typedError(
        `gemini.side_request_block_list 必须是长度不超过 ${MAX_GEMINI_SIDE_REQUEST_BLOCK_LIST} 的路径数组`,
        'invalid_gemini_routing',
      )
    }
    for (const item of gem.side_request_block_list) {
      if (!isValidSideRequestPath(item)) {
        throw typedError(
          'gemini.side_request_block_list 仅允许以 / 开头、无空白字符且非 /internal/* 的路径',
          'invalid_gemini_routing',
        )
      }
    }
  }

  if (Object.hasOwn(gem, 'protocols') && gem.protocols !== undefined) {
    const protocols = asObject(gem.protocols)
    if (!protocols) throw typedError('gemini.protocols 必须是对象', 'invalid_gemini_protocols')
    for (const [key, item] of Object.entries(protocols)) {
      if (!PROTOCOL_KEYS.includes(key)) {
        throw typedError(`gemini.protocols.${key} 不受支持`, 'invalid_gemini_protocols')
      }
      const entry = asObject(item)
      if (!entry) throw typedError(`gemini.protocols.${key} 必须是对象`, 'invalid_gemini_protocols')
      validateBoolean(entry, 'enabled', `gemini.protocols.${key}`, 'invalid_gemini_protocols')
      if (
        Object.hasOwn(entry, 'mode') &&
        entry.mode !== undefined &&
        !['native', 'convert', 'reject'].includes(entry.mode)
      ) {
        throw typedError(`gemini.protocols.${key}.mode 必须是 native、convert 或 reject`, 'invalid_gemini_protocols')
      }
    }
  }

  if (Object.hasOwn(gem, 'pool') && gem.pool !== undefined) {
    const pool = asObject(gem.pool)
    if (!pool) throw typedError('gemini.pool 必须是对象', 'invalid_gemini_pool')
    if (
      Object.hasOwn(pool, 'strategy') &&
      pool.strategy !== undefined &&
      pool.strategy !== null &&
      pool.strategy !== ''
    ) {
      const strat = typeof pool.strategy === 'string' ? pool.strategy.trim().toLowerCase() : ''
      if (!GEMINI_STRATEGIES.includes(strat) && !LEGACY_GEMINI_STRATEGIES.has(strat)) {
        throw typedError('gemini.pool.strategy 必须是 balanced、fill 或 cache_first', 'invalid_gemini_pool')
      }
    }
    validateIntRange(pool, 'accounts_per_daemon', 1, 256, 'gemini.pool', 'invalid_gemini_pool')
    validateBoolean(pool, 'daemon_fault_isolation', 'gemini.pool', 'invalid_gemini_pool')
    validateIntRange(pool, 'max_concurrency_per_account', 1, 64, 'gemini.pool', 'invalid_gemini_pool')
    validateIntRange(pool, 'max_sessions_per_account', 1, 256, 'gemini.pool', 'invalid_gemini_pool')
    validateIntRange(pool, 'min_warm_slots', 0, 16, 'gemini.pool', 'invalid_gemini_pool')
    if (
      Object.hasOwn(pool, 'min_warm_slots') &&
      Object.hasOwn(pool, 'max_concurrency_per_account') &&
      pool.min_warm_slots > pool.max_concurrency_per_account
    ) {
      throw typedError('gemini.pool.min_warm_slots 不能大于 max_concurrency_per_account', 'invalid_gemini_pool')
    }
    if (Object.hasOwn(pool, 'session_idle_ttl_secs') && pool.session_idle_ttl_secs !== undefined) {
      const ttl = pool.session_idle_ttl_secs
      if (typeof ttl !== 'number' || !Number.isInteger(ttl) || (ttl !== 0 && (ttl < 10 || ttl > 86_400))) {
        throw typedError('gemini.pool.session_idle_ttl_secs 必须是 0 或 10 到 86400 之间的整数', 'invalid_gemini_pool')
      }
    }
    if (Object.hasOwn(pool, 'eligibility_probe_interval_secs') && pool.eligibility_probe_interval_secs !== undefined) {
      const interval = pool.eligibility_probe_interval_secs
      if (
        typeof interval !== 'number' ||
        !Number.isInteger(interval) ||
        (interval !== 0 && (interval < 30 || interval > 3_600))
      ) {
        throw typedError(
          'gemini.pool.eligibility_probe_interval_secs 必须是 0 或 30 到 3600 之间的整数',
          'invalid_gemini_pool',
        )
      }
    }
    if (Object.hasOwn(pool, 'account_check_interval_secs') && pool.account_check_interval_secs !== undefined) {
      const interval = pool.account_check_interval_secs
      if (
        typeof interval !== 'number' ||
        !Number.isInteger(interval) ||
        (interval !== 0 && (interval < 60 || interval > 3_600))
      ) {
        throw typedError(
          'gemini.pool.account_check_interval_secs 必须是 0 或 60 到 3600 之间的整数',
          'invalid_gemini_pool',
        )
      }
    }
    if (Object.hasOwn(pool, 'usage_probe_interval_secs') && pool.usage_probe_interval_secs !== undefined) {
      const interval = pool.usage_probe_interval_secs
      if (
        typeof interval !== 'number' ||
        !Number.isInteger(interval) ||
        (interval !== 0 && (interval < 15 || interval > 3_600))
      ) {
        throw typedError(
          'gemini.pool.usage_probe_interval_secs 必须是 0 或 15 到 3600 之间的整数',
          'invalid_gemini_pool',
        )
      }
    }
    validateIntRange(pool, 'usage_probe_concurrency', 1, 8, 'gemini.pool', 'invalid_gemini_pool')
    validateIntRange(pool, 'usage_probe_timeout_ms', 5_000, 60_000, 'gemini.pool', 'invalid_gemini_pool')
    if (Object.hasOwn(pool, 'usage_probe_account_ids') && pool.usage_probe_account_ids !== undefined) {
      const ids = pool.usage_probe_account_ids
      if (!Array.isArray(ids) || ids.length > 512) {
        throw typedError('gemini.pool.usage_probe_account_ids 必须是长度不超过 512 的字符串数组', 'invalid_gemini_pool')
      }
      for (const item of ids) {
        if (typeof item !== 'string' || !item.trim() || item.trim().length > 128) {
          throw typedError('gemini.pool.usage_probe_account_ids 仅允许非空字符串账号 ID', 'invalid_gemini_pool')
        }
      }
    }
    validateIntRange(pool, 'max_queue', 0, 64, 'gemini.pool', 'invalid_gemini_pool')
    validateIntRange(pool, 'queue_timeout_ms', 100, 3_600_000, 'gemini.pool', 'invalid_gemini_pool')
    if (Object.hasOwn(pool, 'timeout_ms') && pool.timeout_ms !== undefined) {
      const t = pool.timeout_ms
      if (typeof t !== 'number' || !Number.isInteger(t) || (t !== 0 && (t < 100 || t > 3_600_000))) {
        throw typedError('gemini.pool.timeout_ms 必须是 0 或 100 到 3600000 之间的整数', 'invalid_gemini_pool')
      }
    }
    validateIntRange(pool, 'first_byte_timeout_ms', 100, 3_600_000, 'gemini.pool', 'invalid_gemini_pool')
    validateIntRange(pool, 'idle_timeout_ms', 100, 3_600_000, 'gemini.pool', 'invalid_gemini_pool')
    validateIntRange(pool, 'mcp_tool_timeout_ms', 100, 3_600_000, 'gemini.pool', 'invalid_gemini_pool')
    validateIntRange(pool, 'circuit_failure_threshold', 0, 20, 'gemini.pool', 'invalid_gemini_pool')
    validateIntRange(pool, 'circuit_open_ms', 1_000, 600_000, 'gemini.pool', 'invalid_gemini_pool')
  }

  if (Object.hasOwn(gem, 'sticky') && gem.sticky !== undefined) {
    const sticky = asObject(gem.sticky)
    if (!sticky) throw typedError('gemini.sticky 必须是对象', 'invalid_gemini_sticky')
    validateBoolean(sticky, 'enabled', 'gemini.sticky', 'invalid_gemini_sticky')
    validateIntRange(sticky, 'ttl_seconds', 0, 604_800, 'gemini.sticky', 'invalid_gemini_sticky')
  }

  if (Object.hasOwn(gem, 'failover') && gem.failover !== undefined) {
    const failover = asObject(gem.failover)
    if (!failover) throw typedError('gemini.failover 必须是对象', 'invalid_gemini_failover')
    validateIntRange(failover, 'max_account_switches', 0, 20, 'gemini.failover', 'invalid_gemini_failover')
    validateIntRange(failover, 'quota_cooldown_ms', 5_000, 3_600_000, 'gemini.failover', 'invalid_gemini_failover')
    validateBoolean(failover, 'unschedulable_on_502', 'gemini.failover', 'invalid_gemini_failover')
  }

  if (Object.hasOwn(gem, 'shm') && gem.shm !== undefined) {
    const shm = asObject(gem.shm)
    if (!shm) throw typedError('gemini.shm 必须是对象', 'invalid_gemini_shm')
    validateBoolean(shm, 'require_shm', 'gemini.shm', 'invalid_gemini_shm')
    validateIntRange(shm, 'request_mb', 1, 64, 'gemini.shm', 'invalid_gemini_shm')
    validateIntRange(shm, 'response_mb', 1, 64, 'gemini.shm', 'invalid_gemini_shm')
  }

  if (Object.hasOwn(gem, 'tool_description_rules') && gem.tool_description_rules !== undefined) {
    validateGeminiToolDescriptionRulesPatch(gem.tool_description_rules, 'gemini.tool_description_rules')
  }

  if (Object.hasOwn(gem, 'acp_overrides') && gem.acp_overrides !== undefined) {
    validateGeminiAcpOverridesPatch(gem.acp_overrides, 'gemini.acp_overrides')
  }

  if (Object.hasOwn(gem, 'waf_sanitizer') && gem.waf_sanitizer !== undefined) {
    validateGeminiWafSanitizerPatch(gem.waf_sanitizer, 'gemini.waf_sanitizer')
  }

  if (Object.hasOwn(gem, 'official_forward') && gem.official_forward !== undefined) {
    if (!asObject(gem.official_forward)) {
      throw typedError('gemini.official_forward 必须是对象', 'invalid_gemini_routing')
    }
  }
}

export function mergeGeminiRouting(previous = {}, patch = {}) {
  const prev = normalizeGeminiRouting(previous)
  const src = asObject(patch) || {}
  const nextProtocols = { ...prev.protocols }
  if (asObject(src.protocols)) {
    for (const key of PROTOCOL_KEYS) {
      if (asObject(src.protocols[key])) {
        nextProtocols[key] = { ...nextProtocols[key], ...src.protocols[key] }
      }
    }
  }
  const prevOfficial = asObject(prev.official_forward)
  const srcOfficial = asObject(src.official_forward)
  let nextOfficial
  if (prevOfficial || srcOfficial) {
    nextOfficial = { ...(prevOfficial || {}), ...(srcOfficial || {}) }
    if (nextOfficial.oauth_client_secret === '********' && prevOfficial?.oauth_client_secret) {
      nextOfficial.oauth_client_secret = prevOfficial.oauth_client_secret
    }
  }
  return normalizeGeminiRouting({
    ...prev,
    ...src,
    protocols: nextProtocols,
    pool: { ...prev.pool, ...(asObject(src.pool) || {}) },
    sticky: { ...prev.sticky, ...(asObject(src.sticky) || {}) },
    failover: { ...prev.failover, ...(asObject(src.failover) || {}) },
    shm: { ...prev.shm, ...(asObject(src.shm) || {}) },
    tool_description_rules: mergeGeminiToolDescriptionRules(prev.tool_description_rules, src.tool_description_rules),
    acp_overrides: mergeGeminiAcpOverrides(prev.acp_overrides, src.acp_overrides),
    waf_sanitizer: mergeGeminiWafSanitizerConfig(prev.waf_sanitizer, src.waf_sanitizer),
    ...(nextOfficial ? { official_forward: nextOfficial } : {}),
  })
}

export function normalizeGeminiRouting(raw = {}) {
  const src = asObject(raw) || {}
  const rawProtocols = asObject(src.protocols) || {}
  const protocols = {}
  for (const key of PROTOCOL_KEYS) {
    const def = DEFAULT_GEMINI_ROUTING.protocols[key]
    const item = asObject(rawProtocols[key]) || {}
    const mode = ['native', 'convert', 'reject'].includes(item.mode) ? item.mode : def.mode
    const enabled = item.enabled !== undefined ? item.enabled !== false && mode !== 'reject' : def.enabled
    protocols[key] = { mode, enabled }
  }

  const rawPool = asObject(src.pool) || {}
  const defPool = DEFAULT_GEMINI_ROUTING.pool
  const maxConc = clampInt(rawPool.max_concurrency_per_account, 1, 64, defPool.max_concurrency_per_account)
  const maxSessions = clampInt(rawPool.max_sessions_per_account, 1, 256, defPool.max_sessions_per_account)
  const minWarm = Math.min(maxConc, clampInt(rawPool.min_warm_slots, 0, 16, defPool.min_warm_slots))
  const rawTtl = rawPool.session_idle_ttl_secs
  const idleTtl = rawTtl === 0 ? 0 : clampInt(rawTtl, 10, 86_400, defPool.session_idle_ttl_secs)
  const rawProbeInterval = rawPool.eligibility_probe_interval_secs
  const eligibilityProbeInterval =
    rawProbeInterval === 0 ? 0 : clampInt(rawProbeInterval, 30, 3_600, defPool.eligibility_probe_interval_secs)
  const rawAccountCheckInterval = rawPool.account_check_interval_secs
  const accountCheckInterval =
    rawAccountCheckInterval === 0
      ? 0
      : clampInt(rawAccountCheckInterval, 60, 3_600, defPool.account_check_interval_secs)
  const rawUsageProbeInterval = rawPool.usage_probe_interval_secs
  const usageProbeInterval =
    rawUsageProbeInterval === 0 ? 0 : clampInt(rawUsageProbeInterval, 15, 3_600, defPool.usage_probe_interval_secs)
  const rawIdleTimeout = Number(rawPool.idle_timeout_ms)
  const isLegacyIdleDefault =
    Number.isFinite(rawIdleTimeout) && Math.round(rawIdleTimeout) === LEGACY_DEFAULT_IDLE_TIMEOUT_MS
  const rawTurnTimeout = Number(rawPool.timeout_ms)
  const isLegacyTimeoutPair =
    isLegacyIdleDefault && Number.isFinite(rawTurnTimeout) && Math.round(rawTurnTimeout) === LEGACY_DEFAULT_TIMEOUT_MS
  const pool = {
    strategy: normalizeGeminiPoolStrategy(rawPool.strategy, defPool.strategy),
    accounts_per_daemon: clampInt(rawPool.accounts_per_daemon, 1, 256, defPool.accounts_per_daemon),
    daemon_fault_isolation: rawPool.daemon_fault_isolation !== false,
    max_concurrency_per_account: maxConc,
    max_sessions_per_account: maxSessions,
    min_warm_slots: minWarm,
    session_idle_ttl_secs: idleTtl,
    max_queue: clampInt(rawPool.max_queue, 0, 64, defPool.max_queue),
    queue_timeout_ms: clampInt(rawPool.queue_timeout_ms, 100, 3_600_000, defPool.queue_timeout_ms),
    timeout_ms: isLegacyTimeoutPair
      ? defPool.timeout_ms
      : rawPool.timeout_ms === 0
        ? 0
        : clampInt(rawPool.timeout_ms, 100, 3_600_000, defPool.timeout_ms),
    first_byte_timeout_ms: clampInt(rawPool.first_byte_timeout_ms, 100, 3_600_000, defPool.first_byte_timeout_ms),
    idle_timeout_ms: isLegacyIdleDefault
      ? defPool.idle_timeout_ms
      : clampInt(rawPool.idle_timeout_ms, 100, 3_600_000, defPool.idle_timeout_ms),
    mcp_tool_timeout_ms: clampInt(rawPool.mcp_tool_timeout_ms, 100, 3_600_000, defPool.mcp_tool_timeout_ms),
    circuit_failure_threshold: clampInt(rawPool.circuit_failure_threshold, 0, 20, defPool.circuit_failure_threshold),
    circuit_open_ms: clampInt(rawPool.circuit_open_ms, 1_000, 600_000, defPool.circuit_open_ms),
    eligibility_probe_interval_secs: eligibilityProbeInterval,
    account_check_interval_secs: accountCheckInterval,
    usage_probe_interval_secs: usageProbeInterval,
    usage_probe_concurrency: clampInt(rawPool.usage_probe_concurrency, 1, 8, defPool.usage_probe_concurrency),
    usage_probe_timeout_ms: clampInt(rawPool.usage_probe_timeout_ms, 5_000, 60_000, defPool.usage_probe_timeout_ms),
    usage_probe_account_ids: normalizeUsageProbeAccountIds(rawPool.usage_probe_account_ids),
  }

  const rawSticky = asObject(src.sticky) || {}
  const defSticky = DEFAULT_GEMINI_ROUTING.sticky
  const sticky = {
    enabled: rawSticky.enabled !== false,
    ttl_seconds: clampInt(rawSticky.ttl_seconds, 0, 604_800, defSticky.ttl_seconds),
  }

  const rawFailover = asObject(src.failover) || {}
  const defFailover = DEFAULT_GEMINI_ROUTING.failover
  const failover = {
    max_account_switches: clampInt(rawFailover.max_account_switches, 0, 20, defFailover.max_account_switches),
    quota_cooldown_ms: clampInt(rawFailover.quota_cooldown_ms, 5_000, 3_600_000, defFailover.quota_cooldown_ms),
    unschedulable_on_502:
      rawFailover.unschedulable_on_502 !== undefined
        ? rawFailover.unschedulable_on_502 !== false
        : defFailover.unschedulable_on_502,
  }

  const rawShm = asObject(src.shm) || {}
  const defShm = DEFAULT_GEMINI_ROUTING.shm
  const shm = {
    require_shm: rawShm.require_shm !== false,
    request_mb: clampInt(rawShm.request_mb, 1, 64, defShm.request_mb),
    response_mb: clampInt(rawShm.response_mb, 1, 64, defShm.response_mb),
  }

  return {
    enabled: src.enabled !== false,
    official_passthrough: src.official_passthrough !== false,
    default_google_search: src.default_google_search !== false,
    attach_native_side_requests: src.attach_native_side_requests !== false,
    intercept_side_requests: src.intercept_side_requests !== false,
    side_request_block_list: Object.hasOwn(src, 'side_request_block_list')
      ? normalizeGeminiSideRequestBlockList(src.side_request_block_list)
      : [...DEFAULT_GEMINI_SIDE_REQUEST_BLOCK_LIST],
    ...(src.gate_derived_sessions === true ? { gate_derived_sessions: true } : {}),
    protocols,
    pool,
    sticky,
    failover,
    shm,
    tool_description_rules: normalizeGeminiToolDescriptionRules(src.tool_description_rules),
    acp_overrides: normalizeGeminiAcpOverrides(src.acp_overrides),
    waf_sanitizer: normalizeGeminiWafSanitizerConfig(src.waf_sanitizer),
    ...(asObject(src.official_forward) ? { official_forward: { ...src.official_forward } } : {}),
  }
}

export function isGeminiProtocolAllowed(protocol, routing = {}) {
  const gemini = normalizeGeminiRouting(routing?.gemini || routing)
  if (!gemini.enabled) {
    return { ok: false, status: 403, code: 'gemini_disabled', message: 'Gemini routing is disabled.' }
  }
  const entry = gemini.protocols[protocol]
  if (!entry || entry.enabled === false || entry.mode === 'reject') {
    return {
      ok: false,
      status: 403,
      code: 'gemini_protocol_disabled',
      message: `Gemini protocol entry '${protocol}' is disabled.`,
    }
  }
  return { ok: true, mode: entry.mode }
}
