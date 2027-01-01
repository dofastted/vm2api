export type BadgeToneMeta = {
  label: string
  cls: string
}

export function lifecycleSlotLabel(row: {
  slot_code?: string | null
  display_slot_code?: string | null
  slot_id?: string | null
}) {
  const current = row.display_slot_code
  const original = row.slot_code
  if (current && original && current !== original)
    return `${current} · 原号 ${original}`
  return current || original || row.slot_id || '—'
}

export const LIFECYCLE_STATUS_META: Record<string, BadgeToneMeta> = {
  active: {
    label: '使用中',
    cls: 'bg-[color:var(--status-ok-bg)] text-[color:var(--status-ok)]',
  },
  swapped: {
    label: '已换号',
    cls: 'bg-muted text-muted-foreground',
  },
  unloaded: {
    label: '已卸载',
    cls: 'bg-muted text-muted-foreground',
  },
  disabled: {
    label: '已停用',
    cls: 'bg-muted text-muted-foreground',
  },
  deleted: {
    label: '已删除',
    cls: 'bg-muted text-muted-foreground',
  },
  migrated: {
    label: '已迁移',
    cls: 'bg-muted text-muted-foreground',
  },
  ended: {
    label: '已结束',
    cls: 'bg-muted text-muted-foreground',
  },
  replaced: {
    label: '已换绑',
    cls: 'bg-muted text-muted-foreground',
  },
  revoked: {
    label: '已吊销',
    cls: 'bg-[color:var(--status-bad-bg)] text-[color:var(--status-bad)]',
  },
  banned: {
    label: '已封禁',
    cls: 'bg-[color:var(--status-bad-bg)] text-[color:var(--status-bad)] ring-1 ring-inset ring-[color:var(--status-bad)]/30',
  },
  invalid: {
    label: '已失效',
    cls: 'bg-[color:var(--status-bad-bg)] text-[color:var(--status-bad)]',
  },
  removed: {
    label: '已移除',
    cls: 'bg-muted text-muted-foreground',
  },
}

export const LIFECYCLE_END_REASON_ZH: Record<string, string> = {
  account_swapped: '换号替换',
  owner_changed: '换租户，重新计费',
  credential_cleared: '手动清除凭证',
  vm_deleted: '槽位删除',
  vm_reset: '槽位重置',
  vm_renamed: '槽位改名',
  env_deleted: '环境删除',
  env_disabled: '环境停用',
  oauth_revoked: 'OAuth 吊销',
  oauth_invalid_grant: '授权失效',
  oauth_no_refresh: '无刷新令牌',
  organization_disabled: '组织已停用',
  account_disabled: '账号已停用',
  account_suspended: '账号已封禁',
  account_tos_disabled: '违反条款封禁',
  permanent_ban: '永久封禁',
  reauth_required: '需重新授权',
  gemini_reimport_account_changed: '重导换号',
  auto_closed: '超时自动关机',
  operator_cancel: '操作员取消',
  reauthorized: '重新授权恢复',
  reimported: '重新导入恢复',
  slot_started: '槽位开机恢复',
  slot_stopped: '槽位已停机',
  schedulable_restored: '已恢复调度',
  schedule_reopened: '已恢复调度',
  manual_recover: '手动恢复',
  manual_disable: '手动停用',
  manual_enable: '手动启用',
  credential_reimport: '重新导入凭证',
  refresh_recovered: '巡检恢复正常',
  manual_refresh_recovered: '手动刷新恢复',
  recovered_before_due: '到期前已恢复',
  gemini_slot_migrated: 'Gemini 槽位迁移',
  replaced: '换绑新凭证',
  cleared: '手动清除',
  deleted: '槽位删除',
  revoked: '凭证吊销',
  banned: '账号封禁',
  expired: '凭证过期',
  reauth: '重新授权',
  disabled: '已停用',
  manual_off: '手动关闭调度',
  verification_required: '需 Google 账号验证',
  account_verification_required: '需 Google 账号验证',
  location_unsupported: '地区不受支持',
  ineligible: '账号资格受限',
  account_ineligible: '账号资格受限',
  oauth_client_mismatch: 'OAuth 客户端不匹配',
  quota_exhausted_paused: '配额耗尽暂停',
  hard_fault_cooldown: '故障冷却',
  proxy_not_ready: '代理不可用',
  license_invalid: '授权无效',
  test_chat_recovered: '测试对话恢复正常',
  suspected_ban: '疑似封禁（复核中）',
  ban_suspected: '疑似封禁（复核中）',
  needs_user_action: '需人工处理',
  auth_dead: '凭证失效',
  offline: '已离线',
  authorized: '已授权',
  active: '正常可用',
  rate_limited_429: '429 限流',
  upstream_overloaded: '上游过载',
  quota_gate_reached: '额度触线',
  seats_full: '会话占位已满',
  concurrency_full: '同时请求数已满',
  sessions_full: '对话窗口满',
  rpm_full: '每分钟请求数已满',
  kernel_busy: '内核会话槽已满',
  quota_cooldown: '配额冷却',
  upstream_cooldown: '上游冷却',
  pool_throttled: '号池限流',
  unhealthy: '状态异常',
  credential_revoked: '凭证吊销',
  account_banned: '账号封禁',
  token_expired: '凭证过期',
  refresh_failed: '刷新失败',
}

const BENIGN_LIVE_STATES = new Set([
  'active',
  'authorized',
  'online',
  'ready',
  'running',
  'ok',
  'valid',
  'unknown',
  'healthy',
])

export function resolveActiveLifecycleHealth(item: {
  status?: string | null
  current_availability?: string | null
  current_health_reason?: string | null
  current_health_detail?: string | null
  last_state?: string | null
  last_reason?: string | null
  last_detail?: string | null
}): {
  reasonKey: string | null
  reasonLabel: string | null
  detail: string | null
} {
  if (item.status !== 'active') {
    return { reasonKey: null, reasonLabel: null, detail: null }
  }
  const cleanReason = (value?: string | null) => {
    const trimmed = value?.trim()
    if (!trimmed) return null
    if (BENIGN_LIVE_STATES.has(trimmed.toLowerCase())) return null
    return trimmed
  }
  const reasonKey =
    cleanReason(item.current_health_reason) ||
    (item.current_availability !== 'available'
      ? cleanReason(item.last_reason) || cleanReason(item.last_state)
      : null)
  const reasonLabel = reasonKey
    ? lifecycleEndReasonLabel(reasonKey)
    : item.current_availability === 'unavailable'
      ? '当前不可用'
      : item.current_availability === 'restricted'
        ? '受限中'
        : null
  const detail =
    item.current_health_detail?.trim() ||
    (item.current_availability !== 'available' &&
    (reasonKey || item.current_availability)
      ? item.last_detail?.trim() || null
      : null)
  return { reasonKey, reasonLabel, detail }
}

export const LIFECYCLE_LOAD_SOURCE_ZH: Record<string, string> = {
  oauth_import: 'OAuth 导入',
  oauth_callback: 'OAuth 授权',
  oauth_pkce: 'OAuth 授权',
  setup_token: 'Setup Token',
  official_setup_token: 'Setup Token',
  api_key: 'API Key',
  apikey: 'API Key',
  gemini_oauth: 'Gemini OAuth',
  gemini_import: 'Gemini 导入',
  gemini_reimport: 'Gemini 重导',
  gemini_apikey: 'Gemini API Key',
  gemini_oauth_import: 'Gemini OAuth 导入',
  gemini_create: 'Gemini 创建',
  gemini_api_key: 'Gemini API Key',
  gemini_oauth_reimport: 'Gemini OAuth 重导',
  gemini_api_key_reimport: 'Gemini API Key 重导',
  gemini_oauth_authorize: 'Gemini OAuth 授权',
  gemini_oauth_rt_reauthorize: 'Gemini RT 重新授权',
  manual_enable: '手动启用',
  manual_recover: '手动恢复',
  schedule_reopened: '恢复调度',
  refresh_recovered: '巡检恢复',
  manual_refresh_recovered: '手动刷新恢复',
  traffic_auto_open: '流量自动建档',
  codex_import: 'Codex 导入',
  codex_oauth: 'Codex OAuth',
  package_import: '配置包导入',
  manual: '手动导入',
  backfill: '历史回填',
  reconcile: '状态同步',
  owner_changed: '换租户，重新计费',
}

export const LIFECYCLE_EVENT_TYPE_META: Record<string, BadgeToneMeta> = {
  imported: {
    label: '导入',
    cls: 'bg-[color:var(--status-ok-bg)] text-[color:var(--status-ok)]',
  },
  reimported: {
    label: '重导',
    cls: 'bg-blue-500/10 text-blue-600 dark:text-blue-400',
  },
  swapped: {
    label: '换号',
    cls: 'bg-[color:var(--status-warn-bg)] text-[color:var(--status-warn)]',
  },
  owner_changed: {
    label: '换租户',
    cls: 'bg-[color:var(--status-warn-bg)] text-[color:var(--status-warn)]',
  },
  migrated: {
    label: '迁移',
    cls: 'bg-blue-500/10 text-blue-600 dark:text-blue-400',
  },
  cleared: {
    label: '清空注销',
    cls: 'bg-muted text-muted-foreground',
  },
  unloaded: {
    label: '清空注销',
    cls: 'bg-muted text-muted-foreground',
  },
  disabled: {
    label: '停用',
    cls: 'bg-muted text-muted-foreground',
  },
  deleted: {
    label: '删除',
    cls: 'bg-muted text-muted-foreground',
  },
  slot_reset: {
    label: '重置',
    cls: 'bg-[color:var(--status-warn-bg)] text-[color:var(--status-warn)]',
  },
  revoked: {
    label: '吊销',
    cls: 'bg-[color:var(--status-bad-bg)] text-[color:var(--status-bad)]',
  },
  banned: {
    label: '封禁',
    cls: 'bg-[color:var(--status-bad-bg)] text-[color:var(--status-bad)] ring-1 ring-inset ring-[color:var(--status-bad)]/30',
  },
  slot_stopped: {
    label: '槽位停机',
    cls: 'bg-muted text-muted-foreground',
  },
  slot_started: {
    label: '槽位开机',
    cls: 'bg-[color:var(--status-ok-bg)] text-[color:var(--status-ok)]',
  },
  auto_close_scheduled: {
    label: '计划自动关机',
    cls: 'bg-[color:var(--status-warn-bg)] text-[color:var(--status-warn)]',
  },
  auto_close_cancelled: {
    label: '已取消自动关机',
    cls: 'bg-blue-500/10 text-blue-600 dark:text-blue-400',
  },
  auto_closed: {
    label: '已自动关机',
    cls: 'bg-[color:var(--status-bad-bg)] text-[color:var(--status-bad)]',
  },
}

export const EVENT_TYPE_FILTER_OPTIONS = [
  'imported',
  'reimported',
  'swapped',
  'owner_changed',
  'migrated',
  'cleared',
  'disabled',
  'deleted',
  'slot_reset',
  'revoked',
  'banned',
  'slot_stopped',
  'slot_started',
  'auto_close_scheduled',
  'auto_close_cancelled',
  'auto_closed',
] as const

export function lifecycleStatusMeta(
  status: string | null | undefined
): BadgeToneMeta {
  const key = String(status || '')
    .trim()
    .toLowerCase()
  return (
    LIFECYCLE_STATUS_META[key] ?? {
      label: key || '未知',
      cls: 'bg-muted text-muted-foreground',
    }
  )
}

export function lifecycleEndReasonLabel(
  reason: string | null | undefined
): string {
  const key = String(reason || '').trim()
  if (!key) return '—'
  return LIFECYCLE_END_REASON_ZH[key.toLowerCase()] ?? key
}

export function lifecycleLoadSourceLabel(
  source: string | null | undefined
): string {
  const key = String(source || '').trim()
  if (!key) return ''
  return LIFECYCLE_LOAD_SOURCE_ZH[key.toLowerCase()] ?? key
}

export function lifecycleEventTypeMeta(
  eventType: string | null | undefined,
  provider?: string | null
): BadgeToneMeta {
  const key = String(eventType || '')
    .trim()
    .toLowerCase()
  const base = LIFECYCLE_EVENT_TYPE_META[key] ?? {
    label: key || '未知事件',
    cls: 'bg-muted text-muted-foreground',
  }
  if (lifecycleProviderKind(provider) === 'gemini') {
    if (key === 'auto_close_scheduled') {
      return { ...base, label: '计划自动停用' }
    }
    if (key === 'auto_close_cancelled') {
      return { ...base, label: '已取消自动停用' }
    }
    if (key === 'auto_closed') {
      return { ...base, label: '已自动停用' }
    }
  }
  return base
}

export function lifecycleActorLabel(actor: string | null | undefined): string {
  const raw = String(actor || '').trim()
  if (!raw) return '—'
  if (raw === 'system') return '系统'
  return raw
}

export function lifecycleProviderKind(
  provider: string | null | undefined
): 'claude' | 'codex' | 'gemini' {
  const key = String(provider || '')
    .trim()
    .toLowerCase()
  if (key === 'openai' || key === 'codex' || key === 'gpt') return 'codex'
  if (key === 'gemini' || key === 'google') return 'gemini'
  return 'claude'
}

export function lifecycleProviderLabel(
  provider: string | null | undefined
): string {
  const kind = lifecycleProviderKind(provider)
  if (kind === 'codex') return 'Codex'
  if (kind === 'gemini') return 'Gemini'
  return 'Claude'
}

export function lifecycleVmRouteId(
  slotId: string | null | undefined,
  provider?: string | null
): string | null {
  const raw = String(slotId || '').trim()
  if (!raw) return null
  if (
    raw.startsWith('gemini:') ||
    String(provider || '')
      .trim()
      .toLowerCase() === 'gemini'
  ) {
    return null
  }
  return raw
}

export function lifecycleGeminiEnvId(
  slotId: string | null | undefined,
  provider?: string | null
): string | null {
  const raw = String(slotId || '').trim()
  if (!raw) return null
  const isGemini =
    raw.startsWith('gemini:') ||
    String(provider || '')
      .trim()
      .toLowerCase() === 'gemini'
  if (!isGemini) return null
  return raw.startsWith('gemini:') ? raw.slice('gemini:'.length) : raw
}
