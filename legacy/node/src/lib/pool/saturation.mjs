/**
 * Naming the cause behind the kernel's single `seats_full`.
 *
 * The Rust scheduler reports one `seats_full` for every kind of saturation
 * (seat book, concurrency, sessions, primary sessions, RPM). The panel may only
 * call it concurrency when the evidence is complete: in-flight requests at the
 * concurrency cap the kernel actually enforces, while both the seat book and
 * the primary-session book are demonstrably below their caps. Missing or
 * unlimited data keeps `seats_full` — an unexplained saturation is never
 * relabelled.
 */

function count(value) {
  if (value == null) return null
  const n = Number(value)
  return Number.isFinite(n) && n >= 0 ? n : null
}

/** First usable number among the node's own fields; `null` when the node has none. */
function nodeCount(node, keys) {
  for (const key of keys) {
    const n = count(node?.[key])
    if (n != null) return n
  }
  return null
}

/**
 * @param {unknown} reasons restrict reasons as reported by the kernel
 * @param {Record<string, unknown> | null | undefined} node live scheduler node
 * @returns {string[]} reasons with `seats_full` renamed only when it is provably concurrency
 */
export function attributeSaturation(reasons, node) {
  const list = Array.isArray(reasons) ? reasons.map((r) => String(r)) : []
  const idx = list.indexOf('seats_full')
  if (idx < 0 || !node) return list

  // Post-split snapshots already name each saturation cause; a co-reported
  // `seats_full` is then a real seat-book condition and must stay as-is.
  if (list.some((r) => r === 'concurrency_full' || r === 'sessions_full' || r === 'rpm_full' || r === 'kernel_busy')) {
    return list
  }

  const sessions = count(node.active_sessions)
  const sessionCap = count(node.max_sessions)
  if (sessions == null || sessionCap == null || sessionCap <= 0) return list
  if (sessions >= sessionCap) return list

  const primary = count(node.active_primary_sessions)
  const primaryCap = count(node.max_primary_sessions)
  if (primary != null && primaryCap != null && primaryCap > 0 && primary >= primaryCap) return list

  const inflight = nodeCount(node, ['effective_in_flight', 'in_flight'])
  const concurrencyCap = nodeCount(node, ['effective_max_concurrency', 'max_concurrency'])
  if (inflight == null || concurrencyCap == null || concurrencyCap <= 0) return list
  if (inflight < concurrencyCap) return list

  list[idx] = 'concurrency_full'
  return list
}

/**
 * Gemini environments have no seat book: their `seats_*` fields carry in-flight
 * requests against the effective concurrency cap, and the kernel's `seats_full`
 * for them means exactly that. Report it as concurrency saturation, replacing
 * the kernel's code so the two never appear side by side.
 *
 * Split-aware snapshots already carry `concurrency_full` from the scheduler;
 * keep those as-is so the list stays idempotent (never two identical codes).
 *
 * @param {unknown} reasons restrict reasons as reported by the kernel
 * @param {{ inflight?: unknown, maxConcurrency?: unknown }} usage
 * @returns {string[]}
 */
export function attributeGeminiSaturation(reasons, { inflight, maxConcurrency } = {}) {
  const list = Array.isArray(reasons) ? reasons.map((r) => String(r)) : []
  const now = count(inflight)
  const cap = count(maxConcurrency)
  if (now == null || cap == null || cap <= 0 || now < cap) return list
  if (list.includes('concurrency_full')) return list
  const idx = list.indexOf('seats_full')
  if (idx >= 0) list[idx] = 'concurrency_full'
  else list.push('concurrency_full')
  return list
}
