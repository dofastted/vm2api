export const BILLING_TIME_ZONE = 'Asia/Shanghai'

const TOKEN_FORMAT: Intl.NumberFormatOptions = {
  minimumFractionDigits: 0,
  maximumFractionDigits: 2,
}

export function formatTokenAmount(n: number | null | undefined): string {
  if (n == null || !Number.isFinite(n)) return '-'
  const abs = Math.abs(n)
  if (abs < 1000) return n.toLocaleString(undefined, TOKEN_FORMAT)
  if (abs < 1_000_000)
    return `${(n / 1000).toLocaleString(undefined, TOKEN_FORMAT)}K`
  return `${(n / 1_000_000).toLocaleString(undefined, TOKEN_FORMAT)}M`
}

const SUB_CENT = new Intl.NumberFormat('en-US', {
  minimumSignificantDigits: 2,
  maximumSignificantDigits: 3,
})

export function formatCurrency(
  v: number | null | undefined,
  digits = 2
): string {
  const value = v != null && Number.isFinite(v) ? v : 0
  const abs = Math.abs(value)
  if (digits === 2 && abs >= 0.000001 && abs < 0.01) {
    const rounded = SUB_CENT.format(value)
    if (Math.abs(Number(rounded)) < 0.01) return `$${rounded}`
  }
  const precision = abs > 0 && abs < 0.000001 ? 8 : digits
  return `$${value.toLocaleString('en-US', {
    minimumFractionDigits: precision,
    maximumFractionDigits: precision,
  })}`
}

export function formatDuration(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms) || ms < 0) return '-'
  if (ms >= 1000) return `${(ms / 1000).toFixed(2)}s`
  return `${Math.round(ms)}ms`
}

export function calculateOutputRate(
  outputTokens: number | null | undefined,
  generationMs: number | null | undefined
): number | null {
  if (
    outputTokens == null ||
    !Number.isFinite(outputTokens) ||
    outputTokens <= 0
  ) {
    return null
  }
  if (
    generationMs == null ||
    !Number.isFinite(generationMs) ||
    generationMs <= 0
  ) {
    return null
  }
  const rate = outputTokens / (generationMs / 1000)
  return Number.isFinite(rate) && rate > 0 ? rate : null
}

const NON_BILLING_ENDPOINTS: Record<string, true> = {
  '/v1/messages/count_tokens': true,
  '/v1/responses/compact': true,
}

export function isNonBillingEndpoint(endpoint: string | null | undefined) {
  if (!endpoint) return false
  const normalized = endpoint.trim().toLowerCase().replace(/\/+$/, '')
  return NON_BILLING_ENDPOINTS[normalized] === true
}
