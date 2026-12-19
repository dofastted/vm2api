import type {
  LoginOutcome,
  TwoFactorCodes,
  TwoFactorSetup,
  TwoFactorStatus,
} from '@/types/panel-auth'
import type {
  AutoStopCancelResponse,
  CragLicenseResponse,
  CredentialLifecycleEventsResponse,
  CredentialLifecyclesResponse,
  VmActiveHours,
  VmQuotaOverride,
} from '@/types/panel-vm'
import * as panelSession from '@/lib/session'
import {
  apiBase,
  expirePanelSession,
  hasSession,
  sessionToken,
} from '@/lib/session'

function readSessionStamp(): string {
  let epoch: number | string = ''
  try {
    if (typeof panelSession.sessionEpoch === 'function') {
      epoch = panelSession.sessionEpoch()
    }
  } catch {
    // Partial test mocks of `@/lib/session` only stub token/base helpers.
  }
  return `${epoch}:${sessionToken()}`
}

function readSessionPrincipal(): string {
  try {
    if (typeof panelSession.storedUser === 'function') {
      return panelSession.storedUser().trim()
    }
  } catch {
    // Partial test mocks of `@/lib/session` only stub token/base helpers.
  }
  return ''
}

function isReadMethod(method?: string): boolean {
  const normalized = (method || 'GET').toUpperCase()
  return normalized === 'GET' || normalized === 'HEAD'
}

function hasSessionPrincipalChanged(beforePrincipal: string): boolean {
  if (!hasSession()) return true
  return readSessionPrincipal() !== beforePrincipal
}

export const SESSION_PRINCIPAL_CHANGED_CODE = 'session_principal_changed'
export const SESSION_PRINCIPAL_CHANGED_WRITE_MESSAGE = '操作已提交，请刷新核实'

export function isSessionChangedError(error: unknown): boolean {
  if (!error || typeof error !== 'object') return false
  const rec = error as { name?: unknown; message?: unknown }
  return rec.name === 'AbortError' && rec.message === 'Session changed'
}

export function isSessionPrincipalChangedError(error: unknown): boolean {
  return (
    error instanceof ApiError && error.code === SESSION_PRINCIPAL_CHANGED_CODE
  )
}

export type PanelErrorMetadata = {
  type?: string
  code?: string
  details?: unknown
  /** 放置预检失败（`placement_preflight_failed`）时的 `error.checks`。 */
  checks?: unknown
  data?: unknown
}

export type NormalizedPanelError = PanelErrorMetadata & {
  message: string
  status: number
}

export class ApiError extends Error {
  status: number
  type?: string
  code: string
  details?: unknown
  checks?: unknown
  data?: unknown

  constructor(
    message: string,
    status = 0,
    metadata: string | PanelErrorMetadata = ''
  ) {
    super(message)
    const normalized =
      typeof metadata === 'string' ? { code: metadata } : metadata
    this.name = 'ApiError'
    this.status = status
    this.type = normalized.type
    this.code = normalized.code || ''
    this.details = normalized.details
    this.checks = normalized.checks
    this.data = normalized.data
  }
}

export function isApiError(error: unknown): error is ApiError {
  return error instanceof ApiError
}

type Json =
  Record<string, unknown> | unknown[] | string | number | boolean | null

function normalizeHeaders(
  input: HeadersInit | undefined
): Record<string, string> {
  if (!input) return {}
  if (input instanceof Headers) {
    const out: Record<string, string> = {}
    input.forEach((value, key) => {
      out[key] = value
    })
    return out
  }
  if (Array.isArray(input)) {
    const out: Record<string, string> = {}
    for (const [key, value] of input) out[key] = value
    return out
  }
  return { ...input }
}

function buildRequestHeaders(
  base: Record<string, string>,
  extra: HeadersInit | undefined,
  body: BodyInit | null | undefined
): Record<string, string> {
  const headers: Record<string, string> = {
    ...base,
    ...normalizeHeaders(extra),
  }
  const hasContentType = Object.keys(headers).some(
    (key) => key.toLowerCase() === 'content-type'
  )
  if (!hasContentType && typeof body === 'string' && body.length > 0) {
    headers['Content-Type'] = 'application/json'
  }
  return headers
}

function authHeaders(): Record<string, string> {
  const headers: Record<string, string> = {}
  const token = sessionToken()
  if (token) headers.Authorization = `Bearer ${token}`
  return headers
}

function asRecord(value: unknown): Record<string, unknown> | null {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null
  return value as Record<string, unknown>
}

export function normalizePanelError(
  payload: unknown,
  status = 0,
  fallback = '请求失败'
): NormalizedPanelError {
  const body = asRecord(payload)
  const error = asRecord(body?.error)
  const message = String(error?.message || body?.message || fallback)
  const type = error?.type == null ? undefined : String(error.type)
  const code = error?.code == null ? undefined : String(error.code)
  return {
    message,
    status,
    ...(type ? { type } : {}),
    ...(code ? { code } : {}),
    ...(Object.prototype.hasOwnProperty.call(error || {}, 'details')
      ? { details: error?.details }
      : {}),
    ...(Object.prototype.hasOwnProperty.call(error || {}, 'checks')
      ? { checks: error?.checks }
      : {}),
    ...(Object.prototype.hasOwnProperty.call(body || {}, 'data')
      ? { data: body?.data }
      : {}),
  }
}

function apiErrorFrom(payload: unknown, status: number, fallback: string) {
  const normalized = normalizePanelError(payload, status, fallback)
  const { message, status: normalizedStatus, ...metadata } = normalized
  return new ApiError(message, normalizedStatus, metadata)
}

/**
 * 没有 message 的失败响应要带上状态码，否则用户反馈里只剩一句没有信息量的
 * 「请求失败」：HTTP/2 下 `res.statusText` 恒为空串，网关返回 HTML 错误页时
 * `res.json()` 又退化成 `{}`，两者叠加就把唯一的线索吞掉了。带上状态码才能
 * 一眼分开网关拦截（403/502）和后端业务错误。
 */
function transportFailure(status: number, statusText = ''): string {
  const text = String(statusText || '').trim()
  if (!status) return '请求失败'
  return text ? `请求失败 (${status} ${text})` : `请求失败 (${status})`
}

function unwrapEnvelope(payload: unknown, status: number): unknown {
  const body = asRecord(payload)
  if (!body) return payload
  if (body.ok === false)
    throw apiErrorFrom(body, status, transportFailure(status))
  return body.data !== undefined ? body.data : payload
}

function isPanelApiPath(path: string): boolean {
  return path.startsWith('/api/panel/') && path !== '/api/panel/login'
}

async function fetchPanelWithStamp(
  path: string,
  opts: RequestInit = {}
): Promise<{
  res: Response
  staleSession: boolean
  stamp: string
  principal: string
}> {
  const url = `${apiBase() || ''}${path}`
  const stamp = readSessionStamp()
  const principal = readSessionPrincipal()
  const res = await fetch(url, {
    ...opts,
    credentials: 'include',
    headers: buildRequestHeaders(authHeaders(), opts.headers, opts.body),
  })
  const panelPath = isPanelApiPath(path)
  const staleSession = panelPath && readSessionStamp() !== stamp
  if (res.status === 401 && panelPath && !staleSession) {
    expirePanelSession()
  }
  return { res, staleSession, stamp, principal }
}

export async function panelFetch(
  path: string,
  opts: RequestInit = {}
): Promise<Response> {
  const { res } = await fetchPanelWithStamp(path, opts)
  return res
}

export async function api<T = unknown>(
  path: string,
  opts: RequestInit = {}
): Promise<T> {
  if (!hasSession()) throw new ApiError('未登录', 401)
  const { res, staleSession, stamp, principal } = await fetchPanelWithStamp(
    path,
    opts
  )
  const json = (await res.json().catch(() => ({}))) as Json
  if (res.status === 401) {
    if (staleSession) {
      throw new DOMException('Session changed', 'AbortError')
    }
    throw apiErrorFrom(json, res.status, '登录已过期')
  }
  if (!res.ok) {
    throw apiErrorFrom(
      json,
      res.status,
      transportFailure(res.status, res.statusText)
    )
  }
  const data = unwrapEnvelope(json, res.status) as T
  const sessionChanged =
    staleSession || (isPanelApiPath(path) && readSessionStamp() !== stamp)
  if (sessionChanged && hasSessionPrincipalChanged(principal)) {
    if (isReadMethod(opts.method)) {
      throw new DOMException('Session changed', 'AbortError')
    }
    throw new ApiError(SESSION_PRINCIPAL_CHANGED_WRITE_MESSAGE, res.status, {
      code: SESSION_PRINCIPAL_CHANGED_CODE,
    })
  }
  return data
}

export async function cragDeviceApi<T>(path: string, opts: RequestInit = {}) {
  const res = await fetch(`/api/panel/crag-shop/device${path}`, {
    ...opts,
    credentials: 'same-origin',
    cache: 'no-store',
    headers: buildRequestHeaders({}, opts.headers, opts.body),
  })
  const json: unknown = await res.json().catch(() => ({}))
  if (!res.ok)
    throw apiErrorFrom(
      json,
      res.status,
      transportFailure(res.status, res.statusText)
    )
  return unwrapEnvelope(json, res.status) as T
}

export type VmPatch = {
  inference_engine?: 'go' | 'rust' | ''
  persona_preset?: string
  prompt_mask_override?: string | null
  dataplane?: 'wrap' | 'cc' | 'crag' | ''
  crag_kernel_version?: 'legacy' | 'v2' | ''
  /** null = 去掉本槽覆盖，跟随分档 / 全局。 */
  max_concurrency?: number | null
  max_rpm?: number | null
  /** OpenAI only; null clears the pin and follows codex.quota.max_sessions. */
  max_sessions?: number | null
  /** Claude family mode; null clears the slot override. */
  max_primary_sessions?: number | null
  max_subagents_per_session?: number | null
  session_slots?: number | null
  quota_override?: VmQuotaOverride | null
  allowed_models?: string[]
  auth_scheme?: string
  schedule_level?: number | 'auto' | null
  /** 同优先级权重（1–100）；null 恢复默认 10。 */
  weight?: number | null
  /** null = 清除工作时段，恢复 24h 接单。 */
  active_hours?: VmActiveHours | null
  /** Docker 槽在线提升内存（仅上调）。 */
  memory?: string
  machine?: { memory?: string }
}

export function startVmWarmup<T = unknown>(
  id: string,
  body?: { target_rpm?: number }
) {
  return api<T>(`/api/panel/vms/${encodeURIComponent(id)}/warmup`, {
    method: 'POST',
    body: JSON.stringify(body ?? {}),
  })
}

export function graduateVmWarmup<T = unknown>(id: string) {
  return api<T>(`/api/panel/vms/${encodeURIComponent(id)}/warmup/graduate`, {
    method: 'POST',
  })
}

export function patchVm<T = unknown>(id: string, body: VmPatch) {
  return api<T>(`/api/panel/vms/${encodeURIComponent(id)}`, {
    method: 'PATCH',
    body: JSON.stringify(body),
  })
}

export type VmKernelSwitchTarget = {
  dataplane: 'crag' | 'wrap'
  crag_kernel_version?: 'v2' | ''
}

export type VmKernelSwitchJob = VmKernelSwitchTarget & {
  id: string
  vm_id: string
  status: 'running' | 'succeeded' | 'failed'
  started_at: string
  finished_at: string | null
  error: { code: string; message: string } | null
  reclaim_pending?: boolean
  deferred_start?: boolean
  deferred_reason?: string | null
  start_error?: string | null
}

export function startVmKernelSwitch(id: string, body: VmKernelSwitchTarget) {
  return api<VmKernelSwitchJob>(
    `/api/panel/vms/${encodeURIComponent(id)}/kernel-switch`,
    { method: 'POST', body: JSON.stringify(body) }
  )
}

export function getVmKernelSwitch(id: string, signal?: AbortSignal) {
  return api<VmKernelSwitchJob | null>(
    `/api/panel/vms/${encodeURIComponent(id)}/kernel-switch`,
    { signal }
  )
}

export function getVmCragLicense(id: string) {
  return api<CragLicenseResponse>(
    `/api/panel/vms/${encodeURIComponent(id)}/crag-license`
  )
}

export type CredentialLifecyclesQueryParams = {
  provider?: string
  slot_id?: string
  credential_key?: string
  status?: string
  end_reason?: string
  q?: string
  since?: string
  until?: string
  time_field?: 'loaded_at' | 'ended_at' | 'active'
  sort?:
    'loaded_at_desc' | 'ended_at_desc' | 'total_cost_desc' | 'requests_desc'
  limit?: number
  offset?: number
  include_summary?: boolean | 0 | 1
}

export type CredentialLifecycleEventsQueryParams = {
  provider?: string
  slot_id?: string
  lifecycle_id?: string
  credential_key?: string
  event_type?: string
  q?: string
  since?: string
  until?: string
  limit?: number
  offset?: number
}

function buildSearchParams(
  entries: Record<string, string | number | boolean | null | undefined>
): string {
  const sp = new URLSearchParams()
  for (const [key, val] of Object.entries(entries)) {
    if (val === undefined || val === null || val === '') continue
    sp.set(key, String(val))
  }
  const qs = sp.toString()
  return qs ? `?${qs}` : ''
}

export function fetchCredentialLifecycles(
  params: CredentialLifecyclesQueryParams = {},
  signal?: AbortSignal
) {
  const { include_summary, ...rest } = params
  const qs = buildSearchParams({
    ...rest,
    include_summary:
      include_summary === false || include_summary === 0 ? '0' : '1',
  })
  return api<CredentialLifecyclesResponse>(
    `/api/panel/credentials/lifecycles${qs}`,
    { signal }
  )
}

export function fetchCredentialLifecycleEvents(
  params: CredentialLifecycleEventsQueryParams = {},
  signal?: AbortSignal
) {
  const qs = buildSearchParams(params)
  return api<CredentialLifecycleEventsResponse>(
    `/api/panel/credentials/lifecycles/events${qs}`,
    { signal }
  )
}

export function cancelVmAutoStop(id: string) {
  return api<AutoStopCancelResponse>(
    `/api/panel/vms/${encodeURIComponent(id)}/auto-stop/cancel`,
    { method: 'POST' }
  )
}

export function cancelGeminiAutoStop(id: string) {
  return api<AutoStopCancelResponse>(
    `/api/panel/gemini/environments/${encodeURIComponent(id)}/auto-stop/cancel`,
    { method: 'POST' }
  )
}

type LoginPayload = {
  token?: string
  user?: string
  data?: { token?: string; user?: string }
  totp_required?: boolean
  challenge?: string
  expires_in?: number
  error?: { message?: string; code?: string }
  message?: string
}

/** 登录与验证码两步都是公开端点：不带会话、不触发会话过期。 */
async function postLogin(
  base: string,
  path: string,
  body: Record<string, unknown>
): Promise<{ res: Response; json: LoginPayload; url: string }> {
  const url = `${base || ''}${path}`
  let res: Response
  try {
    res = await fetch(url, {
      method: 'POST',
      credentials: 'include',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    })
  } catch {
    throw new ApiError(`无法连接鉴权服务: ${url}`)
  }
  if (res.status === 405)
    throw new ApiError(`405 Method Not Allowed: ${url}`, 405)
  const json = (await res.json().catch(() => ({}))) as LoginPayload
  return { res, json, url }
}

type PanelSessionResult = Extract<LoginOutcome, { kind: 'session' }>

function sessionFrom(
  res: Response,
  json: LoginPayload,
  url: string,
  fallbackUser: string
): PanelSessionResult {
  const token = json.token || json.data?.token || ''
  if (!res.ok || !token) {
    throw new ApiError(
      json.error?.message ||
        json.message ||
        `登录失败 HTTP ${res.status} @ ${url}`,
      res.status,
      { code: json.error?.code || '' }
    )
  }
  return {
    kind: 'session',
    token,
    user: json.user || json.data?.user || fallbackUser,
  }
}

/**
 * 第一步：用户名 + 密码。账号开了两步验证时返回 `kind: 'totp'` 和
 * challenge，调用方再用 {@link loginTotpRequest} 带验证码换会话。
 */
export async function loginRequest(input: {
  username: string
  password: string
  /** 可选：一次性提交验证码，省掉第二步往返。 */
  code?: string
  base?: string
}): Promise<LoginOutcome> {
  const base = input.base ?? apiBase()
  const { res, json, url } = await postLogin(base, '/api/panel/login', {
    username: input.username,
    password: input.password,
    ...(input.code ? { code: input.code } : {}),
  })
  if (json.totp_required && json.challenge) {
    return {
      kind: 'totp',
      challenge: json.challenge,
      expiresIn: Number(json.expires_in) || 300,
    }
  }
  return sessionFrom(res, json, url, input.username)
}

/** 第二步：challenge + 验证码（或恢复码）换会话。 */
export async function loginTotpRequest(input: {
  challenge: string
  code: string
  username?: string
  base?: string
}): Promise<PanelSessionResult> {
  const base = input.base ?? apiBase()
  const { res, json, url } = await postLogin(base, '/api/panel/login/totp', {
    challenge: input.challenge,
    code: input.code,
  })
  return sessionFrom(res, json, url, input.username || '')
}

export function twoFactorStatusRequest() {
  return api<TwoFactorStatus>('/api/panel/2fa')
}

/** 生成待确认的密钥。改动第二因素要重新验证密码。 */
export function twoFactorSetupRequest(password: string) {
  return api<TwoFactorSetup>('/api/panel/2fa/setup', {
    method: 'POST',
    body: JSON.stringify({ password }),
  })
}

export function twoFactorEnableRequest(code: string) {
  return api<TwoFactorCodes>('/api/panel/2fa/enable', {
    method: 'POST',
    body: JSON.stringify({ code }),
  })
}

export function twoFactorDisableRequest(password: string, code: string) {
  return api<TwoFactorStatus>('/api/panel/2fa/disable', {
    method: 'POST',
    body: JSON.stringify({ password, code }),
  })
}

export function twoFactorRecoveryRequest(password: string) {
  return api<TwoFactorCodes>('/api/panel/2fa/recovery', {
    method: 'POST',
    body: JSON.stringify({ password }),
  })
}

/** 管理员解锁：清掉目标账号的两步验证，下次登录只要密码。 */
export function resetUserTwoFactorRequest(id: string) {
  return api<{ username: string; reset: boolean }>(
    `/api/panel/users/${encodeURIComponent(id)}/2fa`,
    { method: 'DELETE' }
  )
}

export function logoutRequest() {
  if (!hasSession()) return
  void panelFetch('/api/panel/logout', { method: 'POST' }).catch(
    () => undefined
  )
}
