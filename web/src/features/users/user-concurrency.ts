import type { PanelUser } from '@/types/panel-users'

export const CONCURRENCY_MIN = 0
export const CONCURRENCY_MAX = 1000
export const CONCURRENCY_DEFAULT = 5

export function parseConcurrency(raw: string): number | null {
  if (!raw.trim()) return null
  const n = Number(raw)
  if (!Number.isInteger(n)) return null
  return n >= CONCURRENCY_MIN && n <= CONCURRENCY_MAX ? n : null
}

export function concurrencyLabel(
  user: Pick<PanelUser, 'role' | 'concurrency'>
): string {
  if (user.role === 'admin' || !user.concurrency) return '不限'
  return String(user.concurrency)
}
