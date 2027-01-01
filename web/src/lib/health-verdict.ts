import type {
  HealthCapacityEntry,
  HealthFinding,
  HealthRecovery,
  HealthScope,
  HealthVerdict,
  LiveModelCooldown,
  Vm,
} from '@/types/panel-vm'
import type { StatusTone } from '@/types/status'

export const REASON_CODE_LABELS: Readonly<Record<string, string>> = {
  account_banned: '账号封禁',
  ban_suspected: '疑似封禁(复核中)',
  credential_revoked: '凭证已吊销',
  reauth: '需重新授权',
  identity_drift: '身份漂移',
  verify_account: '需验证账号',
  location_unsupported: '地区不受支持',
  client_unsupported: '客户端不受支持',
  account_ineligible: '无服务资格',
  auth_rejected: '认证被拒',
  rate_limited: '触发限流(429)',
  quota_exhausted: '额度耗尽',
  overloaded: '上游过载(529)',
  kernel_busy: '内核繁忙',
  host_admission: '宿主机准入受限',
  proxy_egress: '代理出口异常',
  timeout: '上游超时',
  transport: '传输异常',
  breaker_open: '熔断保护中',
  operator_paused: '临时暂停',
  // Legacy / upstream specific aliases
  organization_disabled: '组织已禁用',
  credit_balance: '余额不足',
  identity_verification_required: '需身份核验',
  token_invalidated: '令牌已失效',
  deactivated_workspace: '工作区已停用',
  unauthorized_detail: '未授权访问',
}

export const USER_ACTION_LABELS: Readonly<Record<string, string>> = {
  reauth: '需重新授权',
  verify_account: '需验证账号',
  change_location: '地区不受支持',
  change_client: '客户端不受支持',
  check_eligibility: '无服务资格',
  new_credential: '需更换凭证',
}

export function reasonCodeLabel(code: string | null | undefined): string {
  if (!code) return '未知原因'
  return REASON_CODE_LABELS[code] || USER_ACTION_LABELS[code] || code
}

export function formatScopeLabel(
  scope: HealthScope | string | null | undefined
): string {
  if (!scope) return '全账号'
  if (typeof scope === 'string') {
    if (scope === 'account') return '全账号'
    if (scope.startsWith('group:')) {
      const id = scope.slice('group:'.length)
      return id === 'fable' ? 'Fable' : id
    }
    if (scope.startsWith('model:')) {
      const id = scope.slice('model:'.length)
      return id === 'claude-fable-5' ? 'Fable' : compactModelName(id)
    }
    return scope === 'claude-fable-5' ? 'Fable' : compactModelName(scope)
  }
  if (scope.kind === 'account') return '全账号'
  if (scope.kind === 'quota_group') {
    return scope.id === 'fable' ? 'Fable' : scope.id
  }
  return scope.id === 'claude-fable-5' ? 'Fable' : compactModelName(scope.id)
}

function compactModelName(id: string): string {
  return id.replace(/-20\d{6}$/, '')
}

export function formatRemainingShort(
  untilMs: number | null | undefined,
  nowMs = Date.now()
): string | null {
  if (untilMs == null || !Number.isFinite(untilMs) || untilMs <= nowMs) {
    return null
  }
  const totalSec = Math.max(1, Math.ceil((untilMs - nowMs) / 1000))
  if (totalSec < 60) return `${totalSec}s`
  const totalMin = Math.ceil(totalSec / 60)
  if (totalMin < 60) return `${totalMin}m`
  const totalHours = Math.floor(totalMin / 60)
  const remMin = totalMin % 60
  if (totalHours < 24) {
    return remMin > 0 ? `${totalHours}h ${remMin}m` : `${totalHours}h`
  }
  const days = Math.floor(totalHours / 24)
  const remHours = totalHours % 24
  return remHours > 0 ? `${days}d ${remHours}h` : `${days}d`
}

export function isTrustedActionUrl(url: string | null | undefined): boolean {
  if (!url || typeof url !== 'string') return false
  try {
    const parsed = new URL(url.trim())
    return (
      parsed.protocol === 'https:' &&
      (parsed.hostname === 'accounts.google.com' ||
        parsed.hostname === 'support.google.com')
    )
  } catch {
    return false
  }
}

export function formatRecoveryHint(
  recovery: HealthRecovery | null | undefined,
  nowMs = Date.now()
): string {
  if (!recovery) return '—'
  if (typeof recovery === 'string') {
    return recovery === 'manual' ? '需人工复核' : recovery
  }
  switch (recovery.kind) {
    case 'manual':
      return '需人工复核/解封'
    case 'user_action':
      return USER_ACTION_LABELS[recovery.action || ''] || '需人工处理'
    case 'auto': {
      const rem = formatRemainingShort(recovery.until_ms, nowMs)
      return rem ? `自动恢复 (${rem})` : '到期自动恢复'
    }
    case 'probe': {
      const target =
        recovery.next_probe_at ?? recovery.at_ms ?? recovery.until_ms
      const rem = formatRemainingShort(target, nowMs)
      return rem ? `探针探测 (${rem})` : '等待探针验证'
    }
    default:
      return recovery.kind || '—'
  }
}

export type VerdictPrimaryView = {
  availability: 'available' | 'unavailable'
  restricted: boolean
  tone: StatusTone
  badgeText: string | null
}

function findFinding(
  verdict: HealthVerdict,
  axis: HealthFinding['axis'],
  code?: string
): HealthFinding | undefined {
  return verdict.findings?.find(
    (f) => f.axis === axis && (code == null || f.code === code)
  )
}

function scopePriority(scope?: HealthScope): number {
  if (!scope || scope.kind === 'account') return 0
  if (scope.kind === 'quota_group') return 1
  return 2
}

export function verdictPrimaryView(
  verdict: HealthVerdict,
  nowMs = Date.now()
): VerdictPrimaryView {
  const cred = verdict.credential
  if (cred.kind === 'banned') {
    return {
      availability: 'unavailable',
      restricted: false,
      tone: { key: 'bad', text: '账号封禁', label: '账号封禁', cls: 'bad' },
      badgeText: null,
    }
  }
  if (cred.kind === 'revoked') {
    return {
      availability: 'unavailable',
      restricted: false,
      tone: {
        key: 'revoke',
        text: '凭证已吊销',
        label: '凭证已吊销',
        cls: 'bad',
      },
      badgeText: null,
    }
  }
  if (cred.kind === 'needs_user_action') {
    const label = findFinding(verdict, 'credential', 'identity_drift')
      ? '身份漂移，请重新登录或重新授权'
      : USER_ACTION_LABELS[cred.action] || '需人工处理'
    return {
      availability: 'unavailable',
      restricted: false,
      tone: { key: 'unschedulable', text: label, label, cls: 'bad' },
      badgeText: null,
    }
  }
  if (cred.kind === 'suspected_ban') {
    const f = findFinding(verdict, 'credential', 'ban_suspected')
    const strikes = f?.strikes
    const text = strikes
      ? `疑似封禁 (${strikes.count}/${strikes.threshold})`
      : '疑似封禁(复核中)'
    return {
      availability: 'unavailable',
      restricted: false,
      tone: { key: 'unschedulable', text, label: text, cls: 'bad' },
      badgeText: null,
    }
  }
  if (
    cred.kind === 'unknown' &&
    findFinding(verdict, 'credential', 'auth_rejected')
  ) {
    return {
      availability: 'unavailable',
      restricted: false,
      tone: {
        key: 'unschedulable',
        text: '认证被拒',
        label: '认证被拒',
        cls: 'bad',
      },
      badgeText: null,
    }
  }

  if (verdict.operator_pause && verdict.operator_pause.until_ms > nowMs) {
    const rem = formatRemainingShort(verdict.operator_pause.until_ms, nowMs)
    const text = rem ? `临时暂停 · ${rem}` : '临时暂停'
    return {
      availability: 'unavailable',
      restricted: false,
      tone: { key: 'off', text, label: text, cls: 'off' },
      badgeText: null,
    }
  }

  if (verdict.path?.kind === 'fault') {
    const fault = verdict.path.fault
    if (fault === 'proxy_egress' || fault === 'host_admission') {
      const label = reasonCodeLabel(fault)
      return {
        availability: 'unavailable',
        restricted: false,
        tone: { key: 'unschedulable', text: label, label, cls: 'bad' },
        badgeText: null,
      }
    }
    if (fault === 'breaker_open') {
      return {
        availability: 'available',
        restricted: true,
        tone: {
          key: 'circuit',
          text: '熔断保护中',
          label: '熔断保护中',
          cls: 'caution',
        },
        badgeText: '熔断保护中',
      }
    }
    const label = reasonCodeLabel(fault)
    return {
      availability: 'available',
      restricted: true,
      tone: { key: 'kernel_fault', text: label, label, cls: 'caution' },
      badgeText: label,
    }
  }

  const activeCaps = (verdict.capacity || []).filter(
    (entry): entry is Exclude<HealthCapacityEntry, { kind: 'ok' }> =>
      entry.kind !== 'ok' && entry.until_ms > nowMs
  )
  if (activeCaps.length > 0) {
    activeCaps.sort(
      (a, b) =>
        scopePriority(a.scope) - scopePriority(b.scope) ||
        a.until_ms - b.until_ms
    )
    const first = activeCaps[0]
    const rem = formatRemainingShort(first.until_ms, nowMs)
    const base =
      first.kind === 'quota_exhausted'
        ? '额度耗尽'
        : first.kind === 'overloaded'
          ? '上游过载'
          : '429 限流'
    const scopeLabel =
      first.scope && first.scope.kind !== 'account'
        ? formatScopeLabel(first.scope)
        : null
    const summary = [scopeLabel ? `${scopeLabel} ${base}` : base, rem]
      .filter(Boolean)
      .join(' · ')
    return {
      availability: 'available',
      restricted: true,
      tone: {
        key: first.kind === 'quota_exhausted' ? 'quota_exhausted' : 'cool',
        text: summary,
        label: summary,
        cls: first.kind === 'quota_exhausted' ? 'warn' : 'caution',
      },
      badgeText: summary,
    }
  }

  if (verdict.schedulability?.kind === 'blocked') {
    return {
      availability: 'unavailable',
      restricted: false,
      tone: {
        key: 'unschedulable',
        text: '不可用',
        label: '不可用',
        cls: 'bad',
      },
      badgeText: null,
    }
  }

  return {
    availability: 'available',
    restricted: false,
    tone: { key: 'pool', text: '可用', label: '可用', cls: 'ok' },
    badgeText: null,
  }
}

export type HealthScopePill = {
  id: string
  label: string
  tone: 'warn' | 'caution'
  detail: string
  untilMs: number
}

export function vmScopePills(
  vm: Vm | undefined,
  nowMs = Date.now()
): HealthScopePill[] {
  if (!vm) return []
  const byScope = new Map<string, HealthScopePill>()

  for (const entry of vm.health_verdict?.capacity || []) {
    if (
      entry.kind === 'ok' ||
      !entry.scope ||
      entry.scope.kind === 'account' ||
      entry.until_ms <= nowMs
    ) {
      continue
    }
    const scopeLabel = formatScopeLabel(entry.scope)
    const rem = formatRemainingShort(entry.until_ms, nowMs)
    const kindText =
      entry.kind === 'quota_exhausted'
        ? '额度耗尽'
        : entry.kind === 'overloaded'
          ? '上游过载'
          : '429 限流'
    byScope.set(scopeLabel, {
      id: `${entry.scope.kind}:${entry.scope.id}`,
      label: rem ? `${scopeLabel} · ${rem}` : scopeLabel,
      tone: entry.kind === 'quota_exhausted' ? 'warn' : 'caution',
      detail: rem
        ? `${scopeLabel}：${kindText}，剩余 ${rem}`
        : `${scopeLabel}：${kindText}`,
      untilMs: entry.until_ms,
    })
  }

  for (const mc of (vm.model_cooldowns || []) as LiveModelCooldown[]) {
    if (!mc || mc.cooldown_until_ms <= nowMs) continue
    const scopeLabel = formatScopeLabel(mc.model_scope)
    if (byScope.has(scopeLabel)) continue
    const rem = formatRemainingShort(mc.cooldown_until_ms, nowMs)
    const reasonText = reasonCodeLabel(mc.reason)
    byScope.set(scopeLabel, {
      id: mc.model_scope,
      label: rem ? `${scopeLabel} · ${rem}` : scopeLabel,
      tone:
        mc.reason === 'quota_exhausted' || mc.reason === 'fable_rate_limited'
          ? 'warn'
          : 'caution',
      detail:
        mc.reason === 'quota_exhausted'
          ? `${scopeLabel} 额度耗尽，预计 ${new Date(mc.cooldown_until_ms).toLocaleString()} 恢复`
          : rem
            ? `${scopeLabel}：${reasonText}，剩余 ${rem}`
            : `${scopeLabel}：${reasonText}`,
      untilMs: mc.cooldown_until_ms,
    })
  }

  return Array.from(byScope.values()).sort((a, b) => a.untilMs - b.untilMs)
}

export function vmHasHealthEvidence(
  vm: Vm | undefined,
  nowMs = Date.now()
): boolean {
  if (!vm) return false
  if (vmScopePills(vm, nowMs).length > 0) return true
  const v = vm.health_verdict
  if (!v) return false
  if ((v.findings?.length ?? 0) > 0) return true
  if (v.quarantined) return true
  if (v.credential.kind !== 'unknown' && v.credential.kind !== 'valid') {
    return true
  }
  if (v.path?.kind === 'fault') return true
  if (v.operator_pause && v.operator_pause.until_ms > nowMs) return true
  return false
}
