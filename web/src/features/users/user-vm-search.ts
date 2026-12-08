/** URL state of the users page: `view=vms` opens the user–VM directory. */

export const USER_VM_PAGE_SIZES = [50, 100, 200] as const
export const USER_VM_PAGE_SIZE_DEFAULT = 50

export type UsersSearch = {
  view?: 'vms'
  page?: number
  size?: number
  q?: string
}

function positiveInt(value: unknown): number | undefined {
  const n = Number(value)
  return Number.isInteger(n) && n >= 1 ? n : undefined
}

export function validateUsersSearch(
  search: Record<string, unknown>
): UsersSearch {
  const out: UsersSearch = {}
  if (search.view === 'vms') out.view = 'vms'
  const page = positiveInt(search.page)
  if (page) out.page = page
  const size = positiveInt(search.size)
  if (size && (USER_VM_PAGE_SIZES as readonly number[]).includes(size)) {
    out.size = size
  }
  const q = typeof search.q === 'string' ? search.q.trim() : ''
  if (q) out.q = q
  return out
}

export function userVmPageOf(search: UsersSearch): {
  page: number
  size: number
  q: string
} {
  return {
    page: search.page ?? 1,
    size: search.size ?? USER_VM_PAGE_SIZE_DEFAULT,
    q: search.q ?? '',
  }
}
