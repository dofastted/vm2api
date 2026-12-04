/**
 * Request-size aware first-byte timeout and timeout fault attribution for native Gemini attempts.
 *
 * Long-context turns (300k+ input tokens) routinely take 60-90s+ before the first byte. A fixed
 * 90s first-byte deadline turns them into 504s, and reporting those 504s as node faults drives
 * kin-scheduler's whole-account cooldown ladder (30s -> 600s) even though the account is healthy.
 */

import { isInlinePlainTextMime } from './prompt-normalizer.mjs'

export const ADAPTIVE_FIRST_BYTE = Object.freeze({
  // Inputs at or below this size keep the configured base deadline.
  baseTokens: 100_000,
  // Extra first-byte budget per 1k estimated input tokens above `baseTokens`.
  msPer1kTokens: 150,
  // Upper bound for the adaptive deadline (never lowers a larger configured base).
  maxMs: 240_000,
})

export const REQUEST_SCOPED_TIMEOUT = Object.freeze({
  // Timeouts on inputs at least this large are attributed to the request, not the account.
  minTokens: 200_000,
  // A timeout on an account that completed another turn this recently is not account evidence.
  recentSuccessMs: 120_000,
})

const BYTES_PER_TOKEN = 4
const MAX_COUNTED_BYTES = 16 * 1024 * 1024
const BASE64_DECODED_RATIO = 0.75

/** Bytes an inline base64 payload adds to the prompt: text attachments are inlined, media is not. */
function inlinePayloadBytes(mime, base64Length) {
  return isInlinePlainTextMime(mime) ? base64Length * BASE64_DECODED_RATIO : 0
}

/**
 * Rough input-size estimate (UTF-8 bytes / 4) over every string in the request body.
 * Binary media (Gemini `inlineData`, Anthropic base64 `source`, `data:` URLs) is skipped: it does
 * not drive time-to-first-byte the way text does.
 */
export function estimateGeminiInputTokens(body) {
  if (body == null) return 0
  if (typeof body === 'string') return Math.ceil(Buffer.byteLength(body, 'utf8') / BYTES_PER_TOKEN)
  let bytes = 0
  const stack = [body]
  const seen = new Set()
  while (stack.length && bytes < MAX_COUNTED_BYTES) {
    const node = stack.pop()
    if (typeof node === 'string') {
      const dataUri = /^data:([^;,]+)[^,]{0,100};base64,/i.exec(node)
      if (dataUri) {
        bytes += inlinePayloadBytes(dataUri[1], node.length - dataUri[0].length)
        continue
      }
      bytes += Buffer.byteLength(node, 'utf8')
      continue
    }
    if (!node || typeof node !== 'object' || seen.has(node)) continue
    seen.add(node)
    if (Array.isArray(node)) {
      for (const item of node) stack.push(item)
      continue
    }
    const mime = node.mimeType ?? node.mime_type ?? node.media_type
    const inline = typeof mime === 'string' && typeof node.data === 'string' && node.type !== 'text'
    if (inline) bytes += inlinePayloadBytes(mime, node.data.length)
    for (const [key, value] of Object.entries(node)) {
      if (!(inline && key === 'data')) stack.push(value)
    }
  }
  return Math.ceil(bytes / BYTES_PER_TOKEN)
}

export function adaptiveFirstByteTimeoutMs(baseMs, estimatedInputTokens) {
  const opts = ADAPTIVE_FIRST_BYTE
  const base = Number.isFinite(baseMs) && baseMs > 0 ? baseMs : 0
  const tokens = Number.isFinite(estimatedInputTokens) ? estimatedInputTokens : 0
  if (!base || tokens <= opts.baseTokens) return base
  const extended = base + Math.ceil(((tokens - opts.baseTokens) / 1000) * opts.msPer1kTokens)
  return Math.max(base, Math.min(extended, opts.maxMs))
}

/** Pool policy copy whose `first_byte_timeout_ms` is scaled to the request's input size. */
export function withAdaptiveFirstByteTimeout(pool, estimatedInputTokens) {
  if (!pool || typeof pool !== 'object') return pool
  const base = pool.first_byte_timeout_ms
  const effective = adaptiveFirstByteTimeoutMs(base, estimatedInputTokens)
  if (!effective || effective === base) return pool
  return { ...pool, first_byte_timeout_ms: effective }
}

/**
 * Whether a timeout reported for this attempt should be attributed to the request instead of
 * the Gemini account. Local bridge timeouts stay account/worker faults; kin-scheduler itself
 * exempts timeouts on committed streams.
 */
export function isRequestScopedGeminiTimeout({
  failureReport,
  failureCode = null,
  estimatedInputTokens = 0,
  lastNodeSuccessAt = null,
  now = Date.now(),
}) {
  if (failureReport?.error_class !== 'timeout') return false
  if (failureCode === 'gemini_native_bridge_timeout') return false
  if (Number.isFinite(estimatedInputTokens) && estimatedInputTokens >= REQUEST_SCOPED_TIMEOUT.minTokens) return true
  return Number.isFinite(lastNodeSuccessAt) && now - lastNodeSuccessAt <= REQUEST_SCOPED_TIMEOUT.recentSuccessMs
}

/**
 * Re-label a timeout failure report as request-scoped. `fault_scope` is the explicit signal for
 * schedulers that understand it; the 408/client4xx pair keeps older kin-scheduler builds (which
 * ignore unknown fields) from applying the node cooldown ladder or unbinding the session.
 */
export function toRequestScopedFailureReport(report) {
  return { ...report, http_status: 408, error_class: 'client4xx', fault_scope: 'request' }
}
