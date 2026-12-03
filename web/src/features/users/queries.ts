import { keepPreviousData, queryOptions } from '@tanstack/react-query'
import type {
  PanelUsersPayload,
  UserVmDirectoryPayload,
} from '@/types/panel-users'
import { api } from '@/lib/api'

export function usersQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'users'] as const,
    queryFn: () => api<PanelUsersPayload>('/api/panel/users'),
  })
}

/** Under `['panel', 'users']`, so user mutations that invalidate the list refresh it too. */
export function userVmDirectoryQueryOptions({
  page,
  size,
  q,
}: {
  page: number
  size: number
  q: string
}) {
  return queryOptions({
    queryKey: ['panel', 'users', 'vms', page, size, q] as const,
    queryFn: () => {
      const params = new URLSearchParams({
        limit: String(size),
        offset: String((page - 1) * size),
      })
      if (q) params.set('q', q)
      return api<UserVmDirectoryPayload>(`/api/panel/users/vms?${params}`)
    },
    placeholderData: keepPreviousData,
  })
}
