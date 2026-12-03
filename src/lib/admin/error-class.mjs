/**
 * Request-log error taxonomy for overview + logs.
 * Derived from status / error_code / message so historical rows classify without a migration.
 */

import { isThirdPartyClientMessage, isUsagePolicyErrorMessage } from '../core/errors.mjs'

export const ERROR_CLASSES = {
  auth: { id: 'auth', owner: 'client', label: '认证' },
  request: { id: 'request', owner: 'client', label: '请求格式' },
  signature: { id: 'signature', owner: 'client', label: '思考签名' },
  rate_limit: { id: 'rate_limit', owner: 'provider', label: '限流' },
  quota: { id: 'quota', owner: 'platform', label: '额度' },
  overloaded: { id: 'overloaded', owner: 'provider', label: '过载排队' },
  unavailable: { id: 'unavailable', owner: 'platform', label: '无可用账号' },
  timeout: { id: 'timeout', owner: 'provider', label: '超时' },
  credential: { id: 'credential', owner: 'platform', label: '凭证' },
  proxy: { id: 'proxy', owner: 'platform', label: '代理' },
  upstream: { id: 'upstream', owner: 'provider', label: '上游' },
  gateway_protocol: { id: 'gateway_protocol', owner: 'platform', label: '网关协议' },
  other: { id: 'other', owner: 'platform', label: '其它' },
  distill: { id: 'distill', owner: 'platform', label: '蒸馏拦截' },
  refusal: { id: 'refusal', owner: 'provider', label: '拒答拦截' },
}

const CODE_MAP = {
  auth_failed: 'auth',
  invalid_api_key: 'auth',
  missing_api_key: 'auth',
  api_key_disabled: 'auth',
  api_key_expired: 'auth',
  key_group_mismatch: 'request',
  vm_pool_unavailable: 'request',
  api_key_model_not_allowed: 'request',
  claude_code_only: 'request',
  client_blocked: 'request',
  third_party_client: 'request',
  invalid_json: 'request',
  body_too_large: 'request',
  image_too_large: 'request',
  empty_body: 'request',
  missing_field: 'request',
  invalid_field: 'request',
  invalid_messages: 'request',
  invalid_content: 'request',
  invalid_request: 'request',
  model_required: 'request',
  model_not_supported: 'request',
  protocol_unsupported: 'request',
  convert_failed: 'request',
  vm_workspace_removed: 'request',
  upstream_invalid_request: 'request',
  // Scheduler poison guard: the same error reproduced on several healthy slots, so the
  // request itself is what fails. Its message says "identical error signature (<hash>)",
  // which is a hash of status:code, not a thinking signature.
  poison_abort: 'request',
  gateway_rate_limit: 'rate_limit',
  api_key_rate_limit: 'rate_limit',
  upstream_rate_limit: 'rate_limit',
  quota_5h_safety: 'quota',
  quota_7d_safety: 'quota',
  quota_guard_request_too_large: 'quota',
  api_key_quota_exhausted: 'quota',
  concurrency_limit: 'quota',
  api_key_concurrency_limit: 'quota',
  pool_overloaded: 'overloaded',
  pool_wait_queue_full: 'overloaded',
  pool_queue_timeout: 'overloaded',
  pool_overload_cooldown: 'overloaded',
  pool_rate_limited: 'rate_limit',
  fable_requires_max: 'rate_limit',
  daily_session_limit: 'rate_limit',
  user_concurrency_limit: 'quota',
  account_pool_exhausted: 'unavailable',
  api_pool_exhausted: 'unavailable',
  no_eligible_accounts: 'unavailable',
  no_available_account: 'unavailable',
  pool_unavailable: 'unavailable',
  agent_session_slot_unavailable: 'unavailable',
  risk_route_unavailable: 'unavailable',
  server_overloaded: 'overloaded',
  server_is_overloaded: 'overloaded',
  overloaded_error: 'overloaded',
  upstream_overloaded: 'overloaded',
  provider_overloaded: 'overloaded',
  runtime_queue_full: 'overloaded',
  runtime_queue_timeout: 'overloaded',
  slot_busy: 'overloaded',
  // Session admission happens locally, before an upstream attempt. In particular,
  // session_busy can carry a session_queue_timeout message; do not infer provider timeout.
  session_busy: 'other',
  session_in_flight: 'other',
  session_queue_full: 'other',
  session_queue_timeout: 'other',
  session_node_busy: 'other',
  // Kernel / slot local storage / worker exit: platform side, not provider overload or rate limit.
  continuation_storage_error: 'other',
  tool_grant_storage_error: 'other',
  tool_grant_wal_error: 'other',
  storage_unavailable: 'other',
  worker_process_exit: 'other',
  scheduler_unavailable: 'other',
  codex_kernel_unavailable: 'other',
  gemini_host_unavailable: 'other',
  kernel_unavailable: 'other',
  restore_in_progress: 'other',
  wrap_connection_error: 'other',
  upstream_timeout: 'timeout',
  stream_incomplete: 'timeout',
  client_cancelled: 'timeout',
  request_cancelled: 'timeout',
  client_aborted: 'timeout',
  selection_cancelled: 'timeout',
  gemini_inference_cancelled: 'timeout',
  ECONNRESET: 'timeout',
  aborted: 'timeout',
  upstream_auth_error: 'credential',
  oauth_need_reimport: 'credential',
  oauth_refresh_failed: 'credential',
  token_revoked: 'credential',
  oauth_revoked: 'credential',
  oauth_invalid_grant: 'credential',
  usage_limit_reached: 'quota',
  image_generation_unavailable: 'request',
  gemini_oauth_required: 'credential',
  gemini_auth_failed: 'credential',
  gemini_account_suspended: 'credential',
  gemini_account_ineligible: 'credential',
  gemini_location_unsupported: 'credential',
  gemini_account_verification_required: 'credential',
  gemini_proxy_error: 'proxy',
  gemini_proxy_unavailable: 'proxy',
  gemini_quota_exhausted: 'quota',
  gemini_content_rejected: 'refusal',
  gemini_session_conflict: 'request',
  gemini_invalid_request: 'request',
  gemini_unsupported_turn: 'request',
  license_required: 'other',
  license_expired: 'other',
  license_not_yet_valid: 'other',
  license_invalid: 'other',
  license_binding_mismatch: 'other',
  license_payload_key_mismatch: 'other',
  license_unconfigured: 'other',
  license_crag_host_over_quota: 'other',
  local_slot_storage: 'other',
  local_slot_worker: 'other',
  upstream_error: 'upstream',
  upstream_server_error: 'upstream',
  distill_blocked: 'distill',
  refusal_guard: 'refusal',
  content_filter_refusal: 'refusal',
  policy_blocked: 'refusal',
  risk_tool_blocked: 'refusal',
  system_prompt_rewrite_blocked: 'refusal',
}

export const IGNORED_ERROR_CODES = new Set([
  'client_cancelled',
  'request_cancelled',
  'client_aborted',
  'selection_cancelled',
  'gemini_inference_cancelled',
])

/**
 * Client ingress auth (missing / unknown / disabled / expired sk-kin).
 * Log these rejections without counting them as operational or SLA failures.
 */
export const INGRESS_AUTH_ERROR_CODES = new Set([
  'auth_failed',
  'invalid_api_key',
  'missing_api_key',
  'api_key_disabled',
  'api_key_expired',
])

/** 5h/7d/限流仍算账号可用，SLA 也不把这些请求当失败。入口坏钥匙同口径。 */
export const SLA_OK_ERROR_CODES = new Set([
  ...IGNORED_ERROR_CODES,
  ...INGRESS_AUTH_ERROR_CODES,
  'upstream_rate_limit',
  'gateway_rate_limit',
  'api_key_rate_limit',
  'quota_5h_safety',
  'quota_7d_safety',
  'quota_guard_request_too_large',
  'daily_session_limit',
  'api_key_quota_exhausted',
  'concurrency_limit',
  'api_key_concurrency_limit',
  'distill_blocked',
  'refusal_guard',
  'content_filter_refusal',
  'policy_blocked',
  'risk_tool_blocked',
  'system_prompt_rewrite_blocked',
  'key_group_mismatch',
  'vm_pool_unavailable',
  'api_key_model_not_allowed',
  'claude_code_only',
  'client_blocked',
  'third_party_client',
  // Pool queue full / timeout moved from 429 to 529; SLA keeps counting them as it did at 429.
  'pool_overloaded',
  'pool_wait_queue_full',
  'pool_queue_timeout',
  'pool_overload_cooldown',
])

export function ignoredErrorSqlList() {
  return [...IGNORED_ERROR_CODES].map((code) => `'${code}'`).join(', ')
}

export function slaOkErrorSqlList() {
  return [...SLA_OK_ERROR_CODES].map((code) => `'${code}'`).join(', ')
}

/** Default mute: invalid-key 401s flood the log list without being an ops failure. */
export const DEFAULT_MUTED_ERROR_CLASSES = ['auth']

export function normalizeMutedErrorClasses(raw) {
  const allowed = new Set(Object.keys(ERROR_CLASSES))
  const list = Array.isArray(raw) ? raw : String(raw || '').split(',')
  return [...new Set(list.map((s) => String(s).trim()).filter((id) => allowed.has(id)))]
}

/** Missing field → default mute auth. Explicit `[]` means show everything. */
export function resolveMutedErrorClasses(raw) {
  if (raw == null) return DEFAULT_MUTED_ERROR_CLASSES.slice()
  return normalizeMutedErrorClasses(raw)
}

export function ingressAuthSql() {
  const codes = [...INGRESS_AUTH_ERROR_CODES].map((code) => `'${code}'`).join(', ')
  const cred = "'upstream_auth_error','oauth_need_reimport','oauth_refresh_failed'"
  return `(
    IFNULL(error_code, '') IN (${codes})
    OR (
      status IN (401, 403)
      AND IFNULL(vm_id, '') = ''
      AND IFNULL(error_code, '') NOT IN (${cred})
    )
  )`
}

/**
 * The muted `auth` class, matching `classifyRequestError`: a slotless 401/403 is ingress auth
 * unless its code already names another class. Policy refusals (claude_code_only,
 * key_group_mismatch, distill_blocked…) are 403s too and must stay visible.
 */
function mutedAuthSql() {
  const classified = Object.keys(CODE_MAP)
    .filter((code) => CODE_MAP[code] !== 'auth')
    .map((code) => `'${code}'`)
    .join(',')
  const ingressCodes = [...INGRESS_AUTH_ERROR_CODES].map((code) => `'${code}'`).join(', ')
  return `(${ingressAuthSql()} AND IFNULL(error_code, '') NOT IN (${classified}) AND (IFNULL(error_code, '') = '' OR IFNULL(error_code, '') IN (${ingressCodes})))`
}

export function excludeErrorClassSql(classes) {
  const list = Array.isArray(classes)
    ? classes
    : String(classes || '')
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean)
  const parts = []
  for (const id of list) {
    if (id === 'auth') parts.push(`NOT ${mutedAuthSql()}`)
  }
  return parts.length ? `(${parts.join(' AND ')})` : ''
}

/**
 * Thinking / thought signature failures only (Anthropic thinking blocks, Gemini
 * thought_signature). Must not match unrelated "signature" wording such as the
 * scheduler's "identical error signature (<hash>)" or payload package signatures.
 * Matched against lowercased text.
 */
const THINKING_SIGNATURE_RE =
  /thought[._\s-]?signature|thinking[._\s-]?signature|signature[`'"]?\s+(?:in|for|of)\s+[`'"]?(?:redacted_)?thinking|thinking[`'"]?\s+block|must contain thinking/

function hay(row) {
  return `${row?.error_code || ''} ${row?.error_message || ''}`.toLowerCase()
}

function isLocalOrLicenseErrorCode(code = '', subCode = '') {
  return /^(?:license|local_slot)_/.test(code) || /^(?:license|local_slot)_/.test(subCode)
}

function isApiEndpointUpstreamRow(row = {}) {
  return Boolean(row?.endpoint_id || row?.endpointId || row?.via === 'api-kernel')
}

function isOauthCredentialFailure(row = {}, text = '', code = '') {
  if (isLocalOrLicenseErrorCode(code, String(row?.error_details?.sub_category || '').trim())) {
    return false
  }
  if (code === 'upstream_auth_error' || code === 'oauth_need_reimport' || code === 'oauth_refresh_failed') {
    return true
  }
  if (row?.vm_id) return true
  const status = Number(row?.status) || 0
  if (status === 401 || status === 403) {
    if (isApiEndpointUpstreamRow(row)) return true
    if (code && !INGRESS_AUTH_ERROR_CODES.has(code)) return true
  }
  return /oauth|reimport|revoked|access token|refresh_token|invalid_grant/.test(text)
}

export function isIgnoredClientCancel(row = {}) {
  const status = Number(row?.status) || 0
  const code = String(row?.error_code || '').trim()
  if (status >= 400 && status !== 499) return false
  if (IGNORED_ERROR_CODES.has(code)) return true
  return /client_aborted|request_cancelled|selection_cancelled|context canceled/i.test(hay(row))
}

export function isErrorRow(row) {
  if (isIgnoredClientCancel(row)) return false
  const status = Number(row?.status) || 0
  // HTTP 2xx already committed to the client. leftover error_code
  // (stream_incomplete after first-byte message_start) must not paint 超时.
  if (status > 0 && status < 400) return false
  return status >= 400 || !!row?.error_code
}

export function classifyRequestError(row = {}) {
  if (!isErrorRow(row)) return null
  const status = Number(row.status) || 0
  const code = String(row.error_code || '').trim()
  const subCode = String(row.error_details?.sub_category || '').trim()
  const text = hay(row)
  const isLocalOrLicense = isLocalOrLicenseErrorCode(code, subCode)
  let id = isLocalOrLicense ? 'other' : CODE_MAP[code] || CODE_MAP[subCode] || null

  if (!isLocalOrLicense) {
    if (THINKING_SIGNATURE_RE.test(text)) id = 'signature'
    else if ((id === 'upstream' || (!id && status === 503)) && /overload|负载过高/.test(text)) id = 'overloaded'
    else if (!id && /负载过高/.test(text)) id = 'overloaded'
    else if (!id && /no eligible|无可用账号|没有可用账号/.test(text)) id = 'unavailable'
    // Kernel labels an AUP refusal HTTP 400 upstream_invalid_request. The audit
    // feed only reads the refusal class, so the sentence wins over that code.
    // Auth stays credential even when the body quotes the Usage Policy.
    if (
      id !== 'auth' &&
      id !== 'credential' &&
      isUsagePolicyErrorMessage(row?.error_message) &&
      !isOauthCredentialFailure(row, text, code)
    ) {
      id = 'refusal'
    }
    // Kernel / gateway protocol mismatches (e.g. stripped advisor beta or
    // kernel-injected input_schema on a typed server tool) are platform bugs,
    // not client request-format errors.
    if (
      code === 'gateway_protocol_error' ||
      (id === 'request' &&
        status === 400 &&
        /(?:tools\.\d+\.advisor_\w+\.input_schema:\s*extra inputs are not permitted|input tag 'advisor_\w+' found using 'type' does not match)/i.test(
          text,
        ))
    ) {
      id = 'gateway_protocol'
    }
    // "Third-party apps now draw from your extra usage": the caller is not
    // Claude Code. Older rows logged it as refusal_guard; it is a client error.
    if (id !== 'auth' && id !== 'credential' && isThirdPartyClientMessage(row?.error_message)) id = 'request'
    if (
      (id === 'auth' || id === 'upstream') &&
      (status === 401 || status === 403) &&
      !/socks|proxy|cloudflare|just a moment/.test(text) &&
      isOauthCredentialFailure(row, text, code)
    ) {
      id = 'credential'
    }
    if (!id) {
      if (/poison request aborted/.test(text)) id = 'request'
      else if (/extra usage|entitlement|quota|5h|7d/.test(text) && (status === 429 || /quota|usage/.test(text)))
        id = 'quota'
      else if (/socks|proxy|cloudflare|just a moment/.test(text)) id = 'proxy'
      else if (/timeout|aborted|incomplete|deadline/.test(text) || status === 408 || status === 504) id = 'timeout'
      else if (
        INGRESS_AUTH_ERROR_CODES.has(code) ||
        /missing_api|invalid_api|api[_-]?key|missing credentials|invalid credentials/.test(text)
      ) {
        id = isOauthCredentialFailure(row, text, code) ? 'credential' : 'auth'
      } else if (status === 401 || status === 403 || /oauth|reimport|revoked/.test(text)) {
        id = isOauthCredentialFailure(row, text, code) ? 'credential' : 'auth'
      } else if (status === 429) id = 'rate_limit'
      else if (status === 529 || /overload|负载过高/.test(text)) id = 'overloaded'
      else if (status === 503 || /no eligible/.test(text)) id = 'unavailable'
      else if (status === 400 || status === 422) id = 'request'
      else if (status >= 500) id = 'upstream'
      else id = 'other'
    }
  }

  const meta = ERROR_CLASSES[id] || ERROR_CLASSES.other
  return {
    error_class: meta.id,
    error_owner: meta.owner,
    error_label: meta.label,
    error_code: code || `http_${status || 'err'}`,
  }
}

export function enrichLogRow(row) {
  if (!row) return row
  const cls = classifyRequestError(row)
  if (!cls) {
    return { ...row, error_class: null, error_owner: null, error_label: null }
  }
  return { ...row, ...cls }
}

function expandErrorSlotIds(vmIds = []) {
  const out = []
  const seen = new Set()
  const add = (val) => {
    const s = String(val || '').trim()
    if (!s || seen.has(s)) return
    seen.add(s)
    out.push(s)
  }
  for (const id of vmIds) {
    const s = String(id || '').trim()
    if (!s) continue
    add(s)
    if (s.startsWith('gemini:')) add(s.slice('gemini:'.length))
    else if (s.startsWith('gemini-') || s.startsWith('gmock-')) add(`gemini:${s}`)
  }
  return out
}

function loadErrorSlotCodeMap(db, vmIds = []) {
  const map = new Map()
  if (!db?.prepare) return map
  const list = expandErrorSlotIds(vmIds)
  if (!list.length) return map
  try {
    const ph = list.map(() => '?').join(', ')
    const rows = db
      .prepare(
        `SELECT slot_id, raw_id, slot_code FROM slot_identities WHERE slot_id IN (${ph}) OR raw_id IN (${ph}) ORDER BY active DESC, updated_at DESC`,
      )
      .all(...list, ...list)
    for (const r of rows) {
      const code = r?.slot_code ? String(r.slot_code).trim() : null
      if (!code) continue
      if (r.slot_id && !map.has(String(r.slot_id))) map.set(String(r.slot_id), code)
      if (r.raw_id && !map.has(String(r.raw_id))) map.set(String(r.raw_id), code)
    }
  } catch {}
  return map
}

function resolveErrorVmCode(vmId, slotMap) {
  if (!vmId || !slotMap) return null
  const s = String(vmId).trim()
  if (!s) return null
  const pick = (entry) => {
    if (!entry) return null
    if (typeof entry === 'string') return entry
    if (typeof entry === 'object' && entry.slot_code) return String(entry.slot_code)
    return null
  }
  const get = (k) => (slotMap instanceof Map ? slotMap.get(k) : slotMap[k])
  const direct = pick(get(s))
  if (direct) return direct
  if (s.startsWith('gemini:')) return pick(get(s.slice('gemini:'.length)))
  if (s.startsWith('gemini-') || s.startsWith('gmock-')) return pick(get(`gemini:${s}`))
  return null
}

export function collectErrors(rows = [], { db = null, slotMap = null } = {}) {
  const byClass = new Map()
  const byCode = new Map()
  const byCodeVms = new Map()
  const recent = []
  const resolvedSlotMap = slotMap || (db ? loadErrorSlotCodeMap(db, rows.map((r) => r?.vm_id).filter(Boolean)) : null)

  for (const raw of rows) {
    const row = enrichLogRow(raw)
    if (!row.error_class) continue
    const vmId = row.vm_id ? String(row.vm_id) : null
    const vmCode = resolveErrorVmCode(vmId, resolvedSlotMap)
    const c = byClass.get(row.error_class) || {
      id: row.error_class,
      label: row.error_label,
      owner: row.error_owner,
      count: 0,
    }
    c.count += 1
    byClass.set(row.error_class, c)

    const key = `${row.error_class}:${row.error_code}`
    const g = byCode.get(key) || {
      error_class: row.error_class,
      error_label: row.error_label,
      error_owner: row.error_owner,
      error_code: row.error_code,
      count: 0,
      last_ts: null,
      last_message: null,
      last_status: null,
      last_model: null,
      last_vm_id: null,
      last_vm_code: null,
    }
    g.count += 1
    if (vmId) {
      let vmCounts = byCodeVms.get(key)
      if (!vmCounts) {
        vmCounts = new Map()
        byCodeVms.set(key, vmCounts)
      }
      vmCounts.set(vmId, (vmCounts.get(vmId) || 0) + 1)
    }
    if (!g.last_ts || String(row.ts || '') > String(g.last_ts || '')) {
      g.last_ts = row.ts || null
      g.last_message = row.error_message ? String(row.error_message).slice(0, 180) : null
      g.last_status = row.status ?? null
      g.last_model = row.upstream_model || row.model || null
      g.last_vm_id = vmId
      g.last_vm_code = vmCode
    } else if (!g.last_vm_id && vmId) {
      g.last_vm_id = vmId
      g.last_vm_code = vmCode
    }
    byCode.set(key, g)
    if (recent.length < 30)
      recent.push({
        ts: row.ts,
        request_id: row.request_id,
        status: row.status,
        model: row.upstream_model || row.model || null,
        vm_id: vmId,
        vm_code: vmCode,
        error_class: row.error_class,
        error_label: row.error_label,
        error_owner: row.error_owner,
        error_code: row.error_code,
        error_message: row.error_message ? String(row.error_message).slice(0, 180) : null,
      })
  }
  const byCodeList = [...byCode.entries()]
    .map(([key, g]) => {
      const vmCounts = byCodeVms.get(key)
      const topVms = vmCounts
        ? [...vmCounts.entries()]
            .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
            .slice(0, 3)
            .map(([vmId, count]) => ({
              vm_id: vmId,
              vm_code: resolveErrorVmCode(vmId, resolvedSlotMap),
              count,
            }))
        : []
      return {
        ...g,
        top_vms: topVms,
      }
    })
    .sort((a, b) => b.count - a.count)
    .slice(0, 20)

  return {
    total: [...byClass.values()].reduce((n, x) => n + x.count, 0),
    by_class: [...byClass.values()].sort((a, b) => b.count - a.count),
    by_code: byCodeList,
    recent,
  }
}
