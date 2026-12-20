import { type GeminiSeats, geminiSeatsOf } from './gemini-operations'

/**
 * Batch import: the row for each of `count` new accounts. The chosen row first,
 * then the other rows with free Gemini seats in list order, one entry per free
 * seat; `null` means no seat is left. Unknown seats put every account on the
 * chosen row, as before.
 */
export function geminiBatchProxyIds(
  chosenId: string,
  rows: readonly { id: string }[],
  count: number,
  seats: GeminiSeats | null | undefined
): (string | null)[] {
  if (!seats) return Array.from({ length: count }, () => chosenId || null)
  const chosen = rows.find((proxy) => proxy.id === chosenId)
  const ordered = chosen
    ? [chosen, ...rows.filter((proxy) => proxy.id !== chosenId)]
    : rows
  const out: (string | null)[] = []
  for (const proxy of ordered) {
    const free = geminiSeatsOf(proxy.id, seats).free
    for (let taken = 0; taken < free && out.length < count; taken += 1) {
      out.push(proxy.id)
    }
  }
  while (out.length < count) out.push(null)
  return out
}
