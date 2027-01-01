/** OpenAI / Codex 模型降级的展示主状态：受限 > 降级 > 正常 > 未探测。 */
export type DegradationKey = 'restricted' | 'degraded' | 'normal' | 'unknown'

export const DEGRADATION_LABEL: Record<DegradationKey, string> = {
  restricted: '受限',
  degraded: '降级',
  normal: '正常',
  unknown: '模型未探测',
}

/** title / tooltip 里附带的英文状态值。 */
export const DEGRADATION_EN: Record<DegradationKey, string> = {
  restricted: 'restricted',
  degraded: 'degraded',
  normal: 'normal',
  unknown: 'unknown',
}

/** 受限账号即使探测为 normal 也按受限展示（受限只由定时/手动探针或手动恢复解除）。 */
export function degradationKey(
  state: { status?: string | null; restricted?: boolean | null } | null
): DegradationKey {
  if (!state) return 'unknown'
  if (state.restricted) return 'restricted'
  if (state.status === 'degraded') return 'degraded'
  if (state.status === 'normal') return 'normal'
  return 'unknown'
}

/** 受限且换代理后计数清零时的说明。 */
export const RESTRICTED_CLEARED_TEXT = '计数已清零，等待定时探针确认恢复'

/** 主状态胶囊配色：受限琥珀、降级红、正常绿、未探测灰。 */
export const DEGRADATION_TONE: Record<DegradationKey, string> = {
  restricted:
    'border-amber-500/40 bg-amber-500/15 text-amber-800 dark:text-amber-300',
  degraded:
    'border-[color:color-mix(in_oklch,var(--status-bad)_35%,transparent)] bg-[color:var(--status-bad-bg)] text-[color:var(--status-bad)]',
  normal:
    'border-[color:color-mix(in_oklch,var(--status-ok)_35%,transparent)] bg-[color:var(--status-ok-bg)] text-[color:var(--status-ok)]',
  unknown: 'border-border/70 bg-muted/60 text-muted-foreground',
}

export type ActiveRecoveryWarmup = {
  maxConcurrency: number
  until: string
  untilMs: number
  remainingLabel: string
}

export function activeRecoveryWarmup(
  state:
    | {
        status?: string | null
        restricted?: boolean | null
        warmup_max_concurrency?: number | null
        warmup_until?: string | null
        warmup_until_ms?: number | null
      }
    | null
    | undefined,
  now: number = Date.now()
): ActiveRecoveryWarmup | null {
  if (!state || state.restricted || state.status === 'degraded') return null
  const maxConcurrency = state.warmup_max_concurrency
  if (
    maxConcurrency == null ||
    !Number.isFinite(maxConcurrency) ||
    maxConcurrency <= 0
  ) {
    return null
  }
  const untilMs =
    state.warmup_until_ms != null && Number.isFinite(state.warmup_until_ms)
      ? state.warmup_until_ms
      : state.warmup_until
        ? Date.parse(state.warmup_until)
        : Number.NaN
  if (!Number.isFinite(untilMs) || untilMs <= now) return null
  const remainingMs = untilMs - now
  const remainingLabel =
    remainingMs >= 3_600_000
      ? `${Math.ceil(remainingMs / 3_600_000)}h`
      : `${Math.max(1, Math.ceil(remainingMs / 60_000))}m`
  return {
    maxConcurrency,
    until: state.warmup_until ?? new Date(untilMs).toISOString(),
    untilMs,
    remainingLabel,
  }
}
