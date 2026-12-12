import {
  geminiModelAvailability,
  type GeminiModelAvailabilityEntry,
  type GeminiModelCatalogEntry,
  type GeminiModelQuotaEntry,
  type GeminiQuotaGroupEntry,
} from '@/lib/gemini-account-status'

export type GeminiQuotaSource = {
  auth_method?: 'oauth' | 'api_key'
  models?: readonly string[]
  account?: {
    model_catalog?: readonly GeminiModelCatalogEntry[]
    quotas?: readonly GeminiModelQuotaEntry[]
    quota_groups?: readonly GeminiQuotaGroupEntry[]
  } | null
  quota_status?: {
    exhausted_models?: readonly string[]
    snapshot_state?: 'fresh' | 'stale' | 'unknown'
  } | null
}

/**
 * Google / Antigravity 模型系列分组（参考 antigravity2api-nodejs）。
 * 顺序固定：Claude → Gemini → Banana（图片生成）→ 其他。
 * 复用 `geminiModelAvailability` 作为单真源，不重复解析配额字段。
 */
export type GeminiQuotaFamilyKey = 'claude' | 'gemini' | 'banana' | 'other'

export type GeminiFamilyModelQuota = {
  id: string
  shortName: string
  remainingPct: number | null
  resetAt: string | null
  exhausted: boolean
  available: boolean
  efforts: string[]
}

export type GeminiQuotaFamilySummary = {
  key: GeminiQuotaFamilyKey
  label: string
  /** 该系列内最低剩余百分比（0-100）；没有任何已探测模型时为 null（不伪造 0% 或 100%）。 */
  remainingPct: number | null
  /** 最早的重置时间 ISO 字符串。 */
  resetAt: string | null
  totalModels: number
  availableModels: number
  exhaustedModels: number
  models: GeminiFamilyModelQuota[]
}

export type GeminiCreditSummary = {
  display: string
  total: number | null
  empty: boolean
  tooltip: string
}

const FAMILY_META: Readonly<Record<GeminiQuotaFamilyKey, { label: string }>> = {
  claude: { label: 'Claude' },
  gemini: { label: 'Gemini' },
  banana: { label: 'Banana' },
  other: { label: '其他' },
}

const FAMILY_ORDER: readonly GeminiQuotaFamilyKey[] = [
  'claude',
  'gemini',
  'banana',
  'other',
]

export function classifyGeminiQuotaFamily(
  modelId: string,
  provider?: 'google' | 'anthropic' | 'openai'
): GeminiQuotaFamilyKey {
  const lower = String(modelId || '')
    .trim()
    .toLowerCase()
  if (lower.includes('claude') || provider === 'anthropic') return 'claude'
  // banana 必须在 gemini 之前检查，因为模型名含 gemini-3.1-flash-image
  if (
    lower.includes('gemini-3.1-flash-image') ||
    (lower.includes('gemini') && lower.includes('image'))
  ) {
    return 'banana'
  }
  if (
    lower.includes('gemini') ||
    lower.includes('publishers/google/') ||
    provider === 'google'
  ) {
    return 'gemini'
  }
  return 'other'
}

export function shortGeminiModelName(modelId: string): string {
  return String(modelId || '')
    .trim()
    .replace(/^models\//i, '')
    .replace(/^publishers\/google\//i, '')
    .replace(/^(?:anti-(?=claude-)|ag-)/i, '')
}

/**
 * 剩余额度语义色档（参考 antigravity2api-nodejs）：
 * - > 50% → ok（绿色）
 * - > 20% → warn（琥珀/橙）
 * - ≤ 20% → bad（红色）
 * - null → unknown（中性灰）
 */
export type RemainingTone = 'ok' | 'warn' | 'bad' | 'unknown'

export function remainingQuotaTone(
  remainingPct: number | null | undefined
): RemainingTone {
  if (remainingPct == null || !Number.isFinite(remainingPct)) return 'unknown'
  if (remainingPct > 50) return 'ok'
  if (remainingPct > 20) return 'warn'
  return 'bad'
}

function clampPct(fraction: number | null): number | null {
  if (fraction == null || !Number.isFinite(fraction)) return null
  return Math.max(0, Math.min(100, fraction * 100))
}

function pickEarliestReset(
  current: string | null,
  candidate: string | null
): string | null {
  if (!candidate) return current
  if (!current) return candidate
  const a = Date.parse(current)
  const b = Date.parse(candidate)
  if (Number.isFinite(a) && Number.isFinite(b)) {
    return b < a ? candidate : current
  }
  return current
}

function toFamilyModel(
  entry: GeminiModelAvailabilityEntry
): GeminiFamilyModelQuota {
  return {
    id: entry.publicId,
    shortName: shortGeminiModelName(entry.publicId),
    remainingPct: clampPct(entry.remainingFraction),
    resetAt: entry.resetAt,
    exhausted: entry.exhausted,
    available: entry.available,
    efforts: entry.efforts,
  }
}

/**
 * 按 Claude / Gemini / Banana / 其他 聚合 Google 账号各系列剩余额度与最早重置时间。
 * 当账号仅有 `quota_groups` 而无 `models`/`quotas` 时，仍从共享分组推导摘要，避免空白。
 */
export function summarizeGeminiQuotaFamilies(
  env: GeminiQuotaSource,
  now = Date.now()
): GeminiQuotaFamilySummary[] {
  if (env.auth_method !== 'oauth') return []

  const availability = geminiModelAvailability(env, now)
  const hideReadings = env.quota_status?.snapshot_state === 'unknown'
  const buckets: Record<GeminiQuotaFamilyKey, GeminiFamilyModelQuota[]> = {
    claude: [],
    gemini: [],
    banana: [],
    other: [],
  }

  for (const item of availability.models) {
    const key = classifyGeminiQuotaFamily(
      item.rawId || item.publicId,
      item.provider
    )
    const model = toFamilyModel(item)
    if (hideReadings) {
      model.remainingPct = null
      model.resetAt = null
    }
    buckets[key].push(model)
  }

  const results: GeminiQuotaFamilySummary[] = []
  for (const key of FAMILY_ORDER) {
    const models = buckets[key]
    if (!models.length) continue
    let minPct: number | null = null
    let bottleneckReset: string | null = null
    let fallbackReset: string | null = null
    let exhaustedModels = 0
    for (const m of models) {
      if (m.exhausted) exhaustedModels += 1
      if (m.resetAt) {
        fallbackReset = pickEarliestReset(fallbackReset, m.resetAt)
      }
      if (m.remainingPct != null) {
        if (minPct == null || m.remainingPct < minPct) {
          minPct = m.remainingPct
          bottleneckReset = m.resetAt
        } else if (m.remainingPct === minPct && m.resetAt) {
          bottleneckReset = pickEarliestReset(bottleneckReset, m.resetAt)
        }
      }
    }
    const earliestReset = minPct != null ? bottleneckReset : fallbackReset
    results.push({
      key,
      label: FAMILY_META[key].label,
      remainingPct: minPct,
      resetAt: earliestReset,
      totalModels: models.length,
      availableModels: models.length - exhaustedModels,
      exhaustedModels,
      models,
    })
  }

  if (results.length > 0) return results

  // 兜底：若尚无模型列表但有共享 quota_groups，按分组名称映射展示
  const groups = env.account?.quota_groups ?? []
  if (!groups.length || hideReadings) return []
  const fallback = new Map<GeminiQuotaFamilyKey, GeminiQuotaFamilySummary>()
  for (const group of groups) {
    const lower = group.name.toLowerCase()
    const key: GeminiQuotaFamilyKey =
      lower.includes('claude') || lower.includes('3p')
        ? 'claude'
        : lower.includes('banana') || lower.includes('image')
          ? 'banana'
          : lower.includes('gemini')
            ? 'gemini'
            : 'other'
    let minPct: number | null = null
    let earliestReset: string | null = null
    let fallbackReset: string | null = null
    for (const win of group.windows) {
      const resetMs = Date.parse(win.reset_at ?? '')
      const validReset =
        Number.isFinite(resetMs) && resetMs > 0 ? (win.reset_at ?? null) : null
      if (Number.isFinite(resetMs) && resetMs > 0 && resetMs <= now) continue
      if (validReset) {
        fallbackReset = pickEarliestReset(fallbackReset, validReset)
      }
      const p = clampPct(win.remaining_fraction)
      if (p != null) {
        if (minPct == null || p < minPct) {
          minPct = p
          earliestReset = validReset
        } else if (p === minPct && validReset) {
          earliestReset = pickEarliestReset(earliestReset, validReset)
        }
      }
    }
    const groupReset = minPct != null ? earliestReset : fallbackReset
    const existing = fallback.get(key)
    if (!existing) {
      fallback.set(key, {
        key,
        label: FAMILY_META[key].label,
        remainingPct: minPct,
        resetAt: groupReset,
        totalModels: 0,
        availableModels: 0,
        exhaustedModels: minPct != null && minPct <= 0 ? 1 : 0,
        models: [],
      })
    } else {
      if (minPct != null) {
        if (existing.remainingPct == null || minPct < existing.remainingPct) {
          existing.remainingPct = minPct
          existing.resetAt = groupReset
        } else if (minPct === existing.remainingPct) {
          existing.resetAt = pickEarliestReset(existing.resetAt, groupReset)
        }
      } else if (existing.remainingPct == null) {
        existing.resetAt = pickEarliestReset(existing.resetAt, groupReset)
      }
    }
  }
  return FAMILY_ORDER.map((k) => fallback.get(k)).filter(
    (item): item is GeminiQuotaFamilySummary => Boolean(item)
  )
}

/** 格式化 Google AI Credits 余额，无数据时返回 null（绝不伪造 0）。 */
export function formatGeminiCredits(
  credits: ReadonlyArray<{ type: string; amount: string }> | null | undefined
): GeminiCreditSummary | null {
  if (!credits?.length) return null
  const valid = credits.filter(
    (c) =>
      c &&
      (String(c.amount ?? '').trim() !== '' ||
        String(c.type ?? '').trim() !== '')
  )
  if (!valid.length) return null

  let sum = 0
  let numericCount = 0
  for (const item of valid) {
    const cleaned = String(item.amount ?? '')
      .replace(/,/g, '')
      .trim()
    const num = Number(cleaned)
    if (cleaned !== '' && Number.isFinite(num)) {
      sum += num
      numericCount += 1
    }
  }

  const display =
    numericCount > 0
      ? Number.isInteger(sum)
        ? sum.toLocaleString('en-US')
        : sum.toFixed(2)
      : String(valid[0].amount || '').trim() || '—'
  const tooltip = valid
    .map((c) => `${c.type || 'Credits'}: ${c.amount || '—'}`)
    .join('\n')

  return {
    display,
    total: numericCount > 0 ? sum : null,
    empty: numericCount > 0 && sum <= 0,
    tooltip: `AI Credits 余额\n${tooltip}`,
  }
}
