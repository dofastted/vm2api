/**
 * `x-kin-queue` request header: whether this request may wait in the Claude pool for a seat.
 *
 * A caller that load-balances across several upstreams (vm2api plus others) would
 * rather hear "busy" at once and send the request elsewhere than have it wait here
 * for a seat. `x-kin-queue: off` asks for exactly that: a seat that can be had right
 * now is taken as usual; otherwise the request fails right away with 529
 * `pool_overloaded` instead of joining the seat queue.
 *
 * The Rust scheduler also skips the two per-conversation waits. A conversation whose
 * home account is busy with other sessions follows the pool's
 * `session_overflow_policy` without the home wait: `spill_immediately` (the default)
 * moves it to another account, `strict` fails it with 429 `session_node_busy`.
 * Turns of one conversation still queue behind each other (`session_queue_timeout_ms`);
 * only the capacity waits are skipped. With `failover.keep_session_home`, a home kernel
 * without a free slot answers 529 `pool_overloaded` (`session_home_slot_busy`) at once.
 */
export const QUEUE_HINT_HEADER = 'x-kin-queue'

const NO_QUEUE_VALUES = new Set(['off', 'none', 'no', 'false', '0'])

function readQueueHeader(headers) {
  if (!headers || typeof headers !== 'object') return undefined
  if (typeof headers.get === 'function') return headers.get(QUEUE_HINT_HEADER)
  if (QUEUE_HINT_HEADER in headers) return headers[QUEUE_HINT_HEADER]
  for (const [key, value] of Object.entries(headers)) {
    if (key.toLowerCase() === QUEUE_HINT_HEADER) return value
  }
  return undefined
}

/** True unless any `x-kin-queue` token disables queueing (`off` / `none` / `no` / `false` / `0`). */
export function queueAllowedByHeaders(headers = {}) {
  const raw = readQueueHeader(headers)
  const items = Array.isArray(raw) ? raw : raw == null ? [] : String(raw).split(',')
  for (const item of items) {
    if (item == null) continue
    if (NO_QUEUE_VALUES.has(String(item).trim().toLowerCase())) return false
  }
  return true
}
