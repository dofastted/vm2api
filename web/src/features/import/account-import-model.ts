import type {
  AccountImportExchangeResponse,
  VmActiveHours,
} from '@/types/panel-vm'

export type AccountImportPlatform = 'anthropic' | 'openai'
export type AccountImportEntryMode = 'oauth' | 'manual'
export type AccountImportTargetMode = 'new' | 'existing'
export type ClaudeManualKind =
  'none' | 'apikey' | 'session_key' | 'token' | 'export_json'
export type CodexManualKind = 'none' | 'auth_json' | 'refresh_token'

export type AccountImportFormState = {
  platform: AccountImportPlatform
  entryMode: AccountImportEntryMode
  targetMode: AccountImportTargetMode
  targetVmId: string
  proxyId: string
  oauthFlavor: 'cai' | 'setup_token'
  draft: AccountImportExchangeResponse | null
  claudeManualKind: ClaudeManualKind
  codexManualKind: CodexManualKind
  manualSecret: string
  manualRefresh: string
  manualEmail: string
  manualInferenceOnly: boolean
  // 可手输、也可由 OAuth 自动回填后继续修改的配置细节
  name: string
  subscriptionExpiresAt: string
  supplierName: string
  note: string
  activeHoursEnabled: boolean
  activeHoursStart: string
  activeHoursEnd: string
  activeHoursTimezone: string
  activeHoursDays: number[]
  timezone: string
  timezoneFollowProxy: boolean
  maxConcurrency: string
  maxRpm: string
  sessionSlots: string
  maxSessions: string
  limit5h: string
  limit7d: string
  dailySessionLimit: string
  dailyImageLimit: string
  scheduleLevel: string
  weight: string
  authScheme: '' | 'authorization_bearer' | 'x_api_key'
  schedulable: boolean
  autoStart: boolean
  runtimeType: '' | 'docker' | 'kvm' | 'host'
  nodeId: string
}

export const INITIAL_ACCOUNT_IMPORT_FORM: AccountImportFormState = {
  platform: 'anthropic',
  entryMode: 'oauth',
  targetMode: 'new',
  targetVmId: '',
  proxyId: '',
  oauthFlavor: 'cai',
  draft: null,
  claudeManualKind: 'apikey',
  codexManualKind: 'auth_json',
  manualSecret: '',
  manualRefresh: '',
  manualEmail: '',
  manualInferenceOnly: false,
  name: '',
  subscriptionExpiresAt: '',
  supplierName: '',
  note: '',
  activeHoursEnabled: false,
  activeHoursStart: '09:00',
  activeHoursEnd: '23:00',
  activeHoursTimezone: '',
  activeHoursDays: [0, 1, 2, 3, 4, 5, 6],
  timezone: '',
  timezoneFollowProxy: false,
  maxConcurrency: '',
  maxRpm: '',
  sessionSlots: '',
  maxSessions: '',
  limit5h: '',
  limit7d: '',
  dailySessionLimit: '',
  dailyImageLimit: '',
  scheduleLevel: '',
  weight: '10',
  authScheme: '',
  schedulable: true,
  autoStart: true,
  runtimeType: '',
  nodeId: '',
}

const HHMM_RE = /^([01]\d|2[0-3]):[0-5]\d$/
const DATE_RE = /^\d{4}-\d{2}-\d{2}$/

function toCalendarDate(raw: string | null | undefined): string {
  const s = String(raw || '').trim()
  if (!s) return ''
  if (DATE_RE.test(s)) return s
  const d = new Date(s)
  if (!Number.isFinite(d.getTime())) return ''
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`
}

/**
 * 将 OAuth 换票返回的非敏感账号元数据自动填充到表单中：
 * - 用户尚未手输的字段（名称、订阅到期、代理、出站方案）自动填入；
 * - 用户已手输的自定义配置全部保留不被覆盖；
 * - 浏览器不接触任何明文 access_token / refresh_token，只保存服务端 `draft_id`。
 */
export function applyAuthExchangeToForm(
  prev: AccountImportFormState,
  exchange: AccountImportExchangeResponse
): AccountImportFormState {
  const profile = exchange.profile ?? {}
  const nextName =
    prev.name.trim() || String(profile.suggested_name || '').trim()
  const nextExpiry =
    prev.subscriptionExpiresAt.trim() ||
    toCalendarDate(profile.subscription_expires_at)
  const nextProxy = prev.proxyId.trim() || String(profile.proxy_id || '').trim()
  const nextEmail = String(profile.email || '').trim() || prev.manualEmail
  const profileScheme =
    profile.auth_scheme === 'x_api_key' ||
    profile.auth_scheme === 'authorization_bearer'
      ? profile.auth_scheme
      : ''
  const nextScheme =
    exchange.platform === 'anthropic' ? prev.authScheme || profileScheme : ''

  return {
    ...prev,
    platform: exchange.platform,
    draft: exchange,
    name: nextName,
    subscriptionExpiresAt: nextExpiry,
    proxyId: nextProxy,
    manualEmail: nextEmail,
    authScheme: nextScheme,
  }
}

function parseOptionalInt(
  raw: string,
  min: number,
  max: number,
  label: string
): { ok: true; value: number | undefined } | { ok: false; error: string } {
  const s = raw.trim()
  if (!s) return { ok: true, value: undefined }
  if (!/^-?\d+$/.test(s)) {
    return { ok: false, error: `${label} 必须是整数` }
  }
  const n = Number(s)
  if (!Number.isInteger(n) || n < min || n > max) {
    return { ok: false, error: `${label} 必须在 ${min} 到 ${max} 之间` }
  }
  return { ok: true, value: n }
}

function parseOptionalPercent(
  raw: string,
  label: string
): { ok: true; value: number | undefined } | { ok: false; error: string } {
  const s = raw.trim()
  if (!s) return { ok: true, value: undefined }
  const n = Number(s)
  if (!Number.isFinite(n) || n < 30 || n > 100) {
    return { ok: false, error: `${label} 必须在 30 到 100 之间` }
  }
  return { ok: true, value: Math.round(n * 100) / 10000 }
}

export function validateAccountImportForm(
  state: AccountImportFormState,
  now = Date.now()
): { ok: true } | { ok: false; error: string } {
  const isCodex = state.platform === 'openai'
  if (state.targetMode === 'existing' && !state.targetVmId.trim()) {
    return { ok: false, error: '请选择要导入的目标槽位' }
  }
  if (state.entryMode === 'oauth') {
    if (!state.draft) {
      return {
        ok: false,
        error:
          '请先完成 OAuth 授权并点击「认证并自动填充」，或切换到手动输入模式',
      }
    }
    if (state.draft.expires_at <= now) {
      return {
        ok: false,
        error: 'OAuth 授权草稿已过期，请重新生成链接并认证',
      }
    }
    if (state.draft.platform !== state.platform) {
      return {
        ok: false,
        error: '已认证的 OAuth 草稿与当前平台不一致，请重新认证或切回原平台',
      }
    }
  } else {
    if (isCodex) {
      if (state.codexManualKind === 'auth_json') {
        const txt = state.manualSecret.trim()
        if (!txt)
          return { ok: false, error: '请粘贴或上传 Codex auth.json 内容' }
        try {
          const parsed = JSON.parse(txt)
          if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
            return { ok: false, error: 'auth.json 必须是 JSON 对象' }
          }
        } catch {
          return { ok: false, error: 'auth.json 格式无效，请检查 JSON 语法' }
        }
      } else if (state.codexManualKind === 'refresh_token') {
        if (!state.manualSecret.trim()) {
          return { ok: false, error: '请输入 Codex refresh_token' }
        }
      }
    } else {
      if (state.claudeManualKind === 'apikey') {
        if (!state.manualSecret.trim()) {
          return { ok: false, error: '请输入 Console API Key (sk-ant-api03-…)' }
        }
      } else if (state.claudeManualKind === 'session_key') {
        if (!state.manualSecret.trim()) {
          return { ok: false, error: '请输入 Claude sessionKey' }
        }
      } else if (state.claudeManualKind === 'token') {
        if (!state.manualSecret.trim()) {
          return { ok: false, error: '请输入 Access Token 或 Setup Token' }
        }
      } else if (state.claudeManualKind === 'export_json') {
        const txt = state.manualSecret.trim()
        if (!txt) return { ok: false, error: '请粘贴或上传账号导出 JSON' }
        try {
          const parsed = JSON.parse(txt)
          if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
            return { ok: false, error: '导出内容必须是 JSON 对象' }
          }
        } catch {
          return { ok: false, error: '账号导出 JSON 格式无效，请检查语法' }
        }
      }
    }
  }

  if (
    state.subscriptionExpiresAt.trim() &&
    !DATE_RE.test(state.subscriptionExpiresAt.trim())
  ) {
    return { ok: false, error: '订阅到期日格式应为 YYYY-MM-DD' }
  }

  if (state.activeHoursEnabled) {
    if (
      !HHMM_RE.test(state.activeHoursStart.trim()) ||
      !HHMM_RE.test(state.activeHoursEnd.trim())
    ) {
      return { ok: false, error: '工作时段开工与收工时间必须为 HH:MM' }
    }
    if (state.activeHoursStart.trim() === state.activeHoursEnd.trim()) {
      return { ok: false, error: '开工与收工时间不能相同' }
    }
    if (!state.activeHoursDays.length) {
      return { ok: false, error: '工作时段至少保留一个工作日' }
    }
  }

  const checks = [
    parseOptionalInt(state.maxConcurrency, 1, 256, '同时请求数'),
    parseOptionalInt(state.maxRpm, 0, 1_000_000, '每分钟请求数'),
    isCodex
      ? parseOptionalInt(state.maxSessions, 0, 256, '活跃对话上限')
      : parseOptionalInt(state.sessionSlots, 1, 20, '会话占位上限'),
    isCodex
      ? parseOptionalInt(state.dailyImageLimit, 0, 100_000, '每日生图上限')
      : parseOptionalInt(state.dailySessionLimit, 0, 100_000, '每日新会话上限'),
    parseOptionalInt(state.weight, 1, 100, '同级权重'),
    !isCodex && state.scheduleLevel.trim()
      ? parseOptionalInt(state.scheduleLevel, 1, 10, '调度优先级')
      : { ok: true as const, value: undefined },
    parseOptionalPercent(state.limit5h, '5H 配额闸门'),
    parseOptionalPercent(state.limit7d, '7D 配额闸门'),
  ]
  for (const r of checks) {
    if (!r.ok) return r
  }
  return { ok: true }
}

/** 构造 `POST /api/panel/vms/account-import/commit` 请求体。 */
export function buildAccountImportCommitPayload(
  state: AccountImportFormState
): Record<string, unknown> {
  const isCodex = state.platform === 'openai'
  const config: Record<string, unknown> = {
    schedulable: state.schedulable,
  }
  if (state.name.trim()) config.name = state.name.trim()
  if (state.subscriptionExpiresAt.trim()) {
    config.subscription_expires_at = state.subscriptionExpiresAt.trim()
  }
  if (state.supplierName.trim()) {
    config.supplier_name = state.supplierName.trim()
  }
  if (state.note.trim()) {
    config.note = state.note.trim()
  }
  if (state.activeHoursEnabled) {
    const ah: VmActiveHours = {
      start: state.activeHoursStart.trim(),
      end: state.activeHoursEnd.trim(),
      days: [...state.activeHoursDays].sort((a, b) => a - b),
    }
    if (state.activeHoursTimezone.trim()) {
      ah.timezone = state.activeHoursTimezone.trim()
    }
    config.active_hours = ah
  }
  if (state.timezoneFollowProxy) {
    config.timezone_follow_proxy = true
  } else if (state.timezone.trim()) {
    config.timezone = state.timezone.trim()
  }

  const conc = parseOptionalInt(state.maxConcurrency, 1, 256, 'max_concurrency')
  if (conc.ok && conc.value !== undefined) config.max_concurrency = conc.value
  const rpm = parseOptionalInt(state.maxRpm, 0, 1_000_000, 'max_rpm')
  if (rpm.ok && rpm.value !== undefined) config.max_rpm = rpm.value

  if (isCodex) {
    const ms = parseOptionalInt(state.maxSessions, 0, 256, 'max_sessions')
    if (ms.ok && ms.value !== undefined) config.max_sessions = ms.value
  } else {
    const ss = parseOptionalInt(state.sessionSlots, 1, 20, 'session_slots')
    if (ss.ok && ss.value !== undefined) config.session_slots = ss.value
    const lvl = parseOptionalInt(state.scheduleLevel, 1, 10, 'schedule_level')
    if (lvl.ok && lvl.value !== undefined) config.schedule_level = lvl.value
    if (state.authScheme) config.auth_scheme = state.authScheme
  }

  const w = parseOptionalInt(state.weight, 1, 100, 'weight')
  if (w.ok && w.value !== undefined && w.value !== 10) {
    config.weight = w.value
  }

  const quotaOverride: Record<string, unknown> = {}
  const l5 = parseOptionalPercent(state.limit5h, 'limit_5h')
  if (l5.ok && l5.value !== undefined) quotaOverride.limit_5h = l5.value
  const l7 = parseOptionalPercent(state.limit7d, 'limit_7d')
  if (l7.ok && l7.value !== undefined) quotaOverride.limit_7d = l7.value
  if (isCodex) {
    const img = parseOptionalInt(
      state.dailyImageLimit,
      0,
      100_000,
      'daily_image_limit'
    )
    if (img.ok && img.value !== undefined) {
      quotaOverride.daily_image_limit = img.value
    }
  } else {
    const daily = parseOptionalInt(
      state.dailySessionLimit,
      0,
      100_000,
      'daily_session_limit'
    )
    if (daily.ok && daily.value !== undefined) {
      quotaOverride.daily_session_limit = daily.value
    }
  }
  if (Object.keys(quotaOverride).length > 0) {
    config.quota_override = quotaOverride
  }

  const payload: Record<string, unknown> = {
    platform: state.platform,
    config,
  }

  if (state.targetMode === 'existing') {
    payload.target_vm_id = state.targetVmId.trim()
    if (state.proxyId.trim()) {
      config.proxy_id = state.proxyId.trim()
    }
  } else {
    const create: Record<string, unknown> = {
      platform: state.platform,
      start: state.autoStart,
    }
    if (state.name.trim()) create.name = state.name.trim()
    if (state.proxyId.trim()) create.proxy_id = state.proxyId.trim()
    if (state.runtimeType) create.runtime_type = state.runtimeType
    if (state.nodeId.trim()) create.node_id = state.nodeId.trim()
    payload.create = create
  }

  if (state.entryMode === 'oauth' && state.draft) {
    payload.draft_id = state.draft.draft_id
  } else if (state.entryMode === 'manual') {
    if (isCodex) {
      if (state.codexManualKind === 'auth_json' && state.manualSecret.trim()) {
        payload.manual_credential = {
          type: 'codex',
          mode: 'json',
          auth_json: JSON.parse(state.manualSecret.trim()),
        }
      } else if (
        state.codexManualKind === 'refresh_token' &&
        state.manualSecret.trim()
      ) {
        payload.manual_credential = {
          type: 'codex',
          mode: 'refresh',
          refresh_token: state.manualSecret.trim(),
        }
      }
    } else {
      if (state.claudeManualKind === 'apikey' && state.manualSecret.trim()) {
        payload.manual_credential = {
          type: 'apikey',
          api_key: state.manualSecret.trim(),
          ...(state.authScheme ? { auth_scheme: state.authScheme } : {}),
        }
      } else if (
        state.claudeManualKind === 'session_key' &&
        state.manualSecret.trim()
      ) {
        payload.manual_credential = {
          session_key: state.manualSecret.trim(),
          ...(state.manualInferenceOnly ? { type: 'setup-token' } : {}),
          ...(state.authScheme ? { auth_scheme: state.authScheme } : {}),
        }
      } else if (
        state.claudeManualKind === 'token' &&
        state.manualSecret.trim()
      ) {
        payload.manual_credential = {
          access_token: state.manualSecret.trim(),
          ...(state.manualRefresh.trim()
            ? { refresh_token: state.manualRefresh.trim() }
            : {}),
          ...(state.manualEmail.trim()
            ? { email: state.manualEmail.trim() }
            : {}),
          ...(state.manualInferenceOnly ? { type: 'setup-token' } : {}),
          ...(state.authScheme ? { auth_scheme: state.authScheme } : {}),
        }
      } else if (
        state.claudeManualKind === 'export_json' &&
        state.manualSecret.trim()
      ) {
        payload.manual_credential = {
          sub2api: JSON.parse(state.manualSecret.trim()),
          ...(state.manualInferenceOnly ? { type: 'setup-token' } : {}),
          ...(state.authScheme ? { auth_scheme: state.authScheme } : {}),
        }
      }
    }
  }

  return payload
}
