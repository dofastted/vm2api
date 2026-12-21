import type { ScheduleState, Vm, VmProxySnap } from '@/types/panel-vm'
import {
  geminiAccountErrorText,
  geminiAccountStatus,
  geminiGoogleAccountBadge,
  geminiHostBlocker,
  geminiUnschedulableLabel,
  isGeminiAuxTabModel,
  isGeminiQuotaUnprobeable,
} from '@/lib/gemini-account-status'
import type {
  GeminiEnvironment,
  GeminiInventory,
} from '@/features/import/gemini-environments'
import { geminiPayloadIssue } from '@/features/import/gemini-operations'

export function geminiPayloadReady(host: GeminiInventory) {
  return (
    host.available &&
    host.payload_state === 'installed' &&
    host.release_activated !== false &&
    !geminiPayloadIssue(host)
  )
}

export function geminiCapacity(vm: Vm) {
  return `${vm.seats_used ?? vm.inflight ?? '—'} / ${vm.seats_max ?? '—'}`
}

function isValidFraction(value: unknown): value is number {
  return (
    typeof value === 'number' &&
    Number.isFinite(value) &&
    value >= 0 &&
    value <= 1
  )
}

type GeminiWindowPick = {
  utilization: number | null
  resetAt: string | null
}

function parseResetMs(resetAt: string | null | undefined): number {
  if (!resetAt) return NaN
  const ms = Date.parse(resetAt)
  // Protobuf zero timestamps (`1970-01-01T00:00:00Z`) mean window not started, not expired.
  return Number.isFinite(ms) && ms > 0 ? ms : NaN
}

function pickTightestWindow(
  entries: ReadonlyArray<{
    remaining_fraction: number | null
    reset_at?: string | null
  }>,
  now: number
): GeminiWindowPick {
  // Reset windows no longer describe current capacity. Missing or zero-epoch reset
  // times retain their existing meaning, matching the scheduler's quota admission.
  const currentEntries = entries.filter((entry) => {
    const reset = parseResetMs(entry.reset_at)
    return !Number.isFinite(reset) || reset > now
  })
  let minRemaining: number | null = null
  let resetAt: string | null = null
  for (const entry of currentEntries) {
    if (!isValidFraction(entry.remaining_fraction)) continue
    const entryReset = Number.isFinite(parseResetMs(entry.reset_at))
      ? (entry.reset_at ?? null)
      : null
    if (minRemaining == null || entry.remaining_fraction < minRemaining) {
      minRemaining = entry.remaining_fraction
      resetAt = entryReset
    } else if (
      entry.remaining_fraction === minRemaining &&
      !resetAt &&
      entryReset
    ) {
      resetAt = entryReset
    }
  }
  if (minRemaining == null) {
    const fallbackReset =
      currentEntries.find((entry) =>
        Number.isFinite(parseResetMs(entry.reset_at))
      )?.reset_at ?? null
    return { utilization: null, resetAt: fallbackReset }
  }
  return {
    utilization: Math.max(0, Math.min(1, 1 - minRemaining)),
    resetAt,
  }
}

const LONG_HORIZON_WINDOW_MS = 6 * 60 * 60 * 1000

export function geminiQuotaWindows(
  environment: GeminiEnvironment,
  now: number = Date.now(),
  sharedOnly = false
): {
  fiveHour: GeminiWindowPick
  weekly: GeminiWindowPick
} {
  // Hide numeric readings when no OAuth subscription exists or the snapshot
  // was explicitly marked unknown. Stale snapshots retain their last valid
  // non-expired window readings while surfacing stale copy via
  // `geminiQuotaLabel` so cards never falsely collapse to "从未探测".
  if (
    environment.auth_method !== 'oauth' ||
    environment.quota_status?.snapshot_state === 'unknown' ||
    isGeminiQuotaUnprobeable(environment)
  ) {
    return {
      fiveHour: { utilization: null, resetAt: null },
      weekly: { utilization: null, resetAt: null },
    }
  }
  const groups = environment.account?.quota_groups ?? []
  // /usage normalizes the period, but hosts can supply different bucket IDs.
  // Prefer a usable canonical bucket; keep aliases from the shared group.
  const dedicated =
    /(?:^|[^a-z0-9])(?:3p|third[ _-]party|anthropic|openai|claude|gpt|argon)(?:[^a-z0-9]|$)/i
  const shared = groups.flatMap((group) =>
    group.windows.filter(
      (window) =>
        window.id === `gemini-${window.period}` ||
        (!dedicated.test(group.name) && !dedicated.test(window.id))
    )
  )
  const groupWindow = (period: '5h' | 'weekly') => {
    const entries = shared.filter((window) => window.period === period)
    if (!entries.length) return null
    const preferred = entries.find((window) => window.id === `gemini-${period}`)
    if (preferred) {
      const reading = pickTightestWindow([preferred], now)
      if (reading.utilization != null) return reading
    }
    return pickTightestWindow(entries, now)
  }
  const fiveHour = groupWindow('5h')
  const weekly = groupWindow('weekly')
  if (sharedOnly) {
    const missing = { utilization: null, resetAt: null }
    return { fiveHour: fiveHour ?? missing, weekly: weekly ?? missing }
  }
  if (fiveHour && weekly) return { fiveHour, weekly }

  // Older hosts only send per-model quotas. A partial group snapshot can
  // fill a missing period from a shared Gemini model, never from a 3P model.
  const account = environment.account
  const quotas = (account?.quotas ?? []).filter((quota) => {
    if (isGeminiAuxTabModel(quota.model)) return false
    if (!groups.length) return true
    if (!shared.length) return false
    const model = account?.model_catalog?.find(
      (entry) => entry.id === quota.model
    )
    if (model) return model.quota_group === 'gemini'
    return /^gemini-/i.test(quota.model) && !dedicated.test(quota.model)
  })
  return {
    fiveHour: fiveHour ?? pickTightestWindow(quotas, now),
    weekly:
      weekly ??
      pickTightestWindow(
        quotas.filter((entry) => {
          const reset = parseResetMs(entry.reset_at)
          return Number.isFinite(reset) && reset - now > LONG_HORIZON_WINDOW_MS
        }),
        now
      ),
  }
}

export function buildProxyMap(
  proxies?: readonly VmProxySnap[]
): ReadonlyMap<string, VmProxySnap> {
  const map = new Map<string, VmProxySnap>()
  if (!proxies) return map
  for (const proxy of proxies) {
    if (proxy.id) map.set(proxy.id, proxy)
  }
  return map
}

/**
 * 轻量时间边界状态值：仅统计 `restriction.until` 与配额窗口 `reset_at` 在 `now` 时已跨过的边界数。
 * 未跨边界时返回值恒定，列表缓存可安全复用原 `Vm` 引用；一旦跨过到期/重置边界即触发单条重算。
 */
export function geminiSlotExpiryEpoch(
  environment: GeminiEnvironment,
  now: number
): number {
  let epoch = 0
  const until = environment.restriction?.until
  if (typeof until === 'number' && Number.isFinite(until) && until <= now) {
    epoch += 1
  }
  const groups = environment.account?.quota_groups
  if (groups) {
    for (const group of groups) {
      for (const window of group.windows) {
        const reset = parseResetMs(window.reset_at)
        if (Number.isFinite(reset) && reset <= now) epoch += 2
      }
    }
  }
  const quotas = environment.account?.quotas
  if (quotas) {
    for (const quota of quotas) {
      const reset = parseResetMs(quota.reset_at)
      if (!Number.isFinite(reset)) continue
      if (reset <= now) epoch += 4
      else if (reset - now <= LONG_HORIZON_WINDOW_MS) epoch += 8
    }
  }
  return epoch
}

/** 是否存在尚未到期的 restriction 或配额 reset_at（用于按需启用共享 60s 刷新时钟）。 */
export function hasGeminiPendingExpiry(
  environments?: readonly GeminiEnvironment[]
): boolean {
  if (!environments?.length) return false
  for (const env of environments) {
    if (
      typeof env.restriction?.until === 'number' &&
      Number.isFinite(env.restriction.until)
    ) {
      return true
    }
    if (
      env.account?.quota_groups?.some((g) =>
        g.windows.some((w) => Number.isFinite(parseResetMs(w.reset_at)))
      )
    ) {
      return true
    }
    if (
      env.account?.quotas?.some((q) =>
        Number.isFinite(parseResetMs(q.reset_at))
      )
    ) {
      return true
    }
  }
  return false
}

export function geminiSlot(
  environment: GeminiEnvironment,
  inventory?: GeminiInventory,
  proxies?: VmProxySnap[] | ReadonlyMap<string, VmProxySnap>,
  now: number = Date.now()
): Vm {
  const { auth_state: auth, account, usage } = environment
  const quota = geminiQuotaWindows(environment, now)
  const hostBlocker = geminiHostBlocker(
    environment,
    inventory,
    geminiPayloadIssue(inventory)
  )
  const status = geminiAccountStatus(environment, hostBlocker)
  const schedulable = auth !== 'disabled' && environment.schedulable !== false
  const restriction =
    environment.restriction &&
    (!environment.restriction.until || environment.restriction.until > now)
      ? environment.restriction
      : null
  const circuit =
    environment.circuit && environment.circuit.state !== 'closed'
      ? environment.circuit
      : null
  const persistedUnsched = environment.unschedulable ?? null
  const googleBadge = geminiGoogleAccountBadge(environment)
  const onboardingGated = Boolean(
    environment.onboarding && environment.onboarding.status !== 'completed'
  )
  const onboardingGateReason = onboardingGated
    ? environment.onboarding?.status === 'failed'
      ? 'onboarding_failed'
      : 'onboarding_in_progress'
    : null
  const accountError = geminiAccountErrorText(account)
  // Transitional schedule_state aligned with Frozen Contract §5:
  // 'on' whenever availability_state === 'available' (restricted lives inside available);
  // 'off' | 'unschedulable' when unavailable.
  const scheduleState: ScheduleState =
    auth === 'authorized' &&
    (persistedUnsched?.reason || googleBadge || onboardingGated)
      ? 'unschedulable'
      : auth === 'disabled' || environment.schedulable === false
        ? 'off'
        : auth === 'reauth_required' ||
            Boolean(persistedUnsched) ||
            Boolean(status.blocker)
          ? 'unschedulable'
          : status.availability === 'unavailable'
            ? 'off'
            : 'on'
  const restrictReasons = environment.restrict_reasons?.length
    ? environment.restrict_reasons
    : status.restricted
      ? [
          ...(environment.quota_status?.state === 'exhausted'
            ? ['quota_gate_reached']
            : []),
          ...(circuit || restriction ? ['rate_limited_429'] : []),
        ]
      : []
  const unavailableReasons = environment.unavailable_reasons?.length
    ? environment.unavailable_reasons
    : status.availability === 'unavailable'
      ? [
          ...(googleBadge?.kind === 'banned'
            ? ['permanent_ban']
            : googleBadge?.kind === 'verification_required'
              ? ['auth_dead']
              : auth === 'disabled' || environment.schedulable === false
                ? ['disabled']
                : auth === 'reauth_required'
                  ? ['auth_dead']
                  : persistedUnsched?.reason
                    ? ['permanent_ban']
                    : environment.proxy_ready === false
                      ? ['proxy_not_ready']
                      : ['disabled']),
        ]
      : []
  const unschedulableReason =
    persistedUnsched?.reason ??
    onboardingGateReason ??
    (googleBadge?.kind === 'verification_required'
      ? 'verification_required'
      : googleBadge?.kind === 'banned'
        ? 'account_tos_disabled'
        : auth === 'reauth_required'
          ? 'reauth_required'
          : (account?.eligibility ?? account?.error_code ?? null))
  const unschedulableText = persistedUnsched
    ? geminiUnschedulableLabel(persistedUnsched.reason, persistedUnsched.detail)
    : (status.blocker ??
      (auth === 'reauth_required' || account?.state === 'error'
        ? accountError
        : null) ??
      hostBlocker)
  const unschedulableDetail =
    persistedUnsched?.detail ??
    (account?.state === 'error' || account?.state === 'reauth_required'
      ? accountError
      : null) ??
    undefined
  const configuredMax =
    typeof environment.max_concurrency === 'number' &&
    Number.isFinite(environment.max_concurrency) &&
    environment.max_concurrency > 0
      ? environment.max_concurrency
      : null
  const seatsMax =
    typeof environment.effective_max_concurrency === 'number' &&
    Number.isFinite(environment.effective_max_concurrency) &&
    environment.effective_max_concurrency > 0
      ? environment.effective_max_concurrency
      : configuredMax != null
        ? environment.auth_method === 'api_key'
          ? configuredMax
          : 1
        : null
  const activeSlots =
    typeof environment.inflight === 'number' &&
    Number.isSafeInteger(environment.inflight) &&
    environment.inflight >= 0
      ? environment.inflight
      : typeof environment.active_slots === 'number' &&
          Number.isSafeInteger(environment.active_slots) &&
          environment.active_slots >= 0
        ? environment.active_slots
        : null
  return {
    id: environment.id,
    slot_code: environment.slot_code ?? null,
    slot_seq: environment.slot_seq ?? null,
    name: environment.name,
    gemini: environment,
    owner_user_id: environment.owner_user_id ?? null,
    supplier: environment.supplier ?? null,
    supplier_id:
      environment.supplier_id ?? environment.supplier?.supplier_id ?? null,
    supplier_name:
      environment.supplier_name ?? environment.supplier?.supplier_name ?? null,
    ...(environment.subscription_expires_at
      ? {
          subscription_expires_at: environment.subscription_expires_at,
          subscription_expires_source:
            environment.subscription_expires_source ?? 'manual',
        }
      : {}),
    origin: environment.owner_user_id ? 'admin_assigned' : 'platform',
    main_pool: 'google',
    availability_state: status.availability,
    restricted: status.restricted,
    restrict_reasons: restrictReasons,
    unavailable_reasons: unavailableReasons,
    weight:
      typeof environment.weight === 'number' &&
      Number.isInteger(environment.weight) &&
      environment.weight >= 1 &&
      environment.weight <= 100
        ? environment.weight
        : 10,
    schedulable,
    schedule_state: scheduleState,
    schedule_level:
      typeof environment.schedule_level === 'number' &&
      Number.isInteger(environment.schedule_level) &&
      environment.schedule_level >= 1 &&
      environment.schedule_level <= 10
        ? environment.schedule_level
        : 5,
    schedule_level_mode:
      environment.schedule_level_mode === 'manual' ? 'manual' : 'auto',
    ...(restriction
      ? {
          restriction_reason: restriction.reason,
          restriction_text: restriction.text,
          restriction_until: restriction.until,
          ...(restriction.until
            ? {
                cooldown_until: restriction.until,
                cooldown_reason: restriction.text,
              }
            : {}),
        }
      : status.restricted && status.restrictReason
        ? {
            restriction_reason: restrictReasons[0] ?? 'quota_gate_reached',
            restriction_text: status.restrictReason,
          }
        : {}),
    ...(circuit ? { circuit } : {}),
    email:
      environment.email ||
      account?.email ||
      account?.principal_email ||
      environment.computer_profile?.account?.principal_email ||
      environment.credential_lifecycle?.email ||
      undefined,
    expires_at: account?.expires_at || undefined,
    ...(environment.lifetime_usage
      ? { lifetime_usage: environment.lifetime_usage }
      : {}),
    ...(environment.credential_lifecycle !== undefined
      ? { credential_lifecycle: environment.credential_lifecycle }
      : {}),
    ...(environment.credential_aggregate !== undefined
      ? { credential_aggregate: environment.credential_aggregate }
      : {}),
    ...(environment.credential_history !== undefined
      ? { credential_history: environment.credential_history }
      : {}),
    ...(environment.auto_stop !== undefined
      ? { auto_stop: environment.auto_stop }
      : {}),
    // Same pool row a normal slot carries, so ProxyChip renders one way for both.
    proxy: (Array.isArray(proxies)
      ? proxies.find((p) => p.id === environment.proxy_id)
      : proxies?.get(environment.proxy_id)) ??
      environment.proxy_view ?? {
        id: environment.proxy_id,
      },
    ...(environment.plan_hidden ? { plan_hidden: true } : {}),
    proxy_id: environment.proxy_id,
    proxy_configured: true,
    credential_mode: environment.auth_method === 'oauth' ? 'oauth' : 'apikey',
    has_token: auth === 'authorized' || (auth === 'disabled' && !!account),
    utilization_5h: quota.fiveHour.utilization,
    reset_5h: quota.fiveHour.resetAt || undefined,
    utilization_7d: quota.weekly.utilization,
    reset_7d: quota.weekly.resetAt || undefined,
    ...(seatsMax != null
      ? {
          seats_used: activeSlots,
          seats_max: seatsMax,
          max_concurrency: seatsMax,
        }
      : {}),
    ...(activeSlots != null ? { inflight: activeSlots } : {}),
    ...(typeof environment.queue_depth === 'number' &&
    Number.isFinite(environment.queue_depth)
      ? { queue_depth: environment.queue_depth }
      : {}),
    ...(typeof environment.rpm === 'number' && Number.isFinite(environment.rpm)
      ? { rpm: environment.rpm }
      : {}),
    ...(typeof environment.active_sessions === 'number' &&
    Number.isFinite(environment.active_sessions)
      ? { session_active: environment.active_sessions }
      : {}),
    ...(usage
      ? {
          today_cost: usage.today_cost,
          today_requests: usage.today_requests,
          today_tokens: usage.today_tokens,
          today_input_tokens: usage.today_input_tokens,
          today_output_tokens: usage.today_output_tokens,
          today_cache_read_tokens: usage.today_cache_read_tokens,
          today_cache_creation_tokens: usage.today_cache_creation_tokens,
          cache_hit_rate: usage.cache_hit_rate,
          window_5h_cost: usage.window_5h_cost,
          window_5h_requests: usage.window_5h_requests,
          window_5h_tokens: usage.window_5h_tokens,
          window_7d_cost: usage.window_7d_cost,
          window_7d_requests: usage.window_7d_requests,
          window_7d_success: usage.window_7d_success,
          window_7d_errors: usage.window_7d_errors,
          window_7d_tokens: usage.window_7d_tokens,
          ...(usage.requests != null ? { requests: usage.requests } : {}),
          total_cost: usage.total_cost,
          total_tokens: usage.total_tokens,
          health_24h: usage.health_24h,
        }
      : {}),
    ...(unschedulableReason
      ? { unschedulable_reason: unschedulableReason }
      : {}),
    unschedulable_text: unschedulableText,
    ...(environment.health_mode !== undefined
      ? { health_mode: environment.health_mode }
      : {}),
    ...(environment.health_verdict !== undefined
      ? { health_verdict: environment.health_verdict }
      : {}),
    ...(Array.isArray(environment.model_cooldowns)
      ? { model_cooldowns: environment.model_cooldowns }
      : {}),
    ...(unschedulableDetail
      ? {
          unschedulable_detail: {
            message: unschedulableDetail,
            ...(persistedUnsched?.upstream_status
              ? { upstream_status: persistedUnsched.upstream_status }
              : {}),
            ...(persistedUnsched?.error_code
              ? { error_code: persistedUnsched.error_code }
              : {}),
          },
        }
      : {}),
    ...(account?.checked_at
      ? {
          last_probe: {
            at: account.checked_at,
            ok: account.state === 'ok' || account.state === 'partial',
            source:
              account.usage_source === 'agy_usage'
                ? 'agy_usage'
                : 'gemini_account_check',
            ...(account.error_code ? { code: account.error_code } : {}),
            ...(accountError ? { error: accountError } : {}),
            ...(typeof account.http_status === 'number'
              ? { status: account.http_status }
              : {}),
          },
        }
      : {}),
  }
}
