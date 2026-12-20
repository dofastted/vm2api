import { queryOptions } from '@tanstack/react-query'
import type {
  OpenAiDegradedConfig,
  PluginDetail,
  PluginListResponse,
  PluginRunResponse,
} from '@/types/panel-plugins'
import { api } from '@/lib/api'

export const PLUGINS_REFETCH_MS = 15_000

export function pluginsListQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'plugins'],
    queryFn: () => api<PluginListResponse>('/api/panel/plugins'),
    refetchInterval: PLUGINS_REFETCH_MS,
  })
}

export function pluginDetailQueryOptions(id: string, runsLimit = 50) {
  return queryOptions({
    queryKey: ['panel', 'plugins', id, runsLimit],
    queryFn: () =>
      api<PluginDetail>(
        `/api/panel/plugins/${encodeURIComponent(id)}?runs_limit=${runsLimit}`
      ),
    enabled: Boolean(id),
    refetchInterval: PLUGINS_REFETCH_MS,
  })
}

export function updatePlugin(
  id: string,
  payload: { enabled?: boolean; config?: Partial<OpenAiDegradedConfig> }
) {
  return api<PluginDetail>(`/api/panel/plugins/${encodeURIComponent(id)}`, {
    method: 'PUT',
    body: JSON.stringify(payload),
  })
}

export function runPlugin(id: string, vmId?: string) {
  return api<PluginRunResponse>(
    `/api/panel/plugins/${encodeURIComponent(id)}/run`,
    {
      method: 'POST',
      body: JSON.stringify(vmId ? { vm_id: vmId } : {}),
    }
  )
}

export function recoverPluginSlot(id: string, vmId: string) {
  return api<{
    plugin_id: string
    vm_id: string
    recovered: boolean
    was_restricted: boolean
  }>(`/api/panel/plugins/${encodeURIComponent(id)}/recover`, {
    method: 'POST',
    body: JSON.stringify({ vm_id: vmId }),
  })
}
