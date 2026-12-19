import type { VmPool } from '@/types/panel-keys'
import { api } from '@/lib/api'

export function vmPoolsQueryOptions() {
  return {
    queryKey: ['panel', 'vm-pools'] as const,
    queryFn: ({ signal }: { signal?: AbortSignal }) =>
      api<{ pools?: VmPool[] }>('/api/panel/vm-pools', { signal }),
    retry: false,
  }
}
