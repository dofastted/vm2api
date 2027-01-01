import { queryOptions } from '@tanstack/react-query'
import type {
  ApiKeysPayload,
  KeyScope,
  KeyScopePreview,
  KeyStatsPayload,
} from '@/types/panel-keys'
import { api } from '@/lib/api'

export function keyScopePreviewQueryOptions(scope: KeyScope, keyId?: string) {
  const body = JSON.stringify({ ...(keyId ? { key_id: keyId } : {}), ...scope })
  return queryOptions({
    queryKey: ['panel', 'api-keys', 'scope-preview', body] as const,
    queryFn: ({ signal }) =>
      api<KeyScopePreview>('/api/panel/api-keys/scope-preview', {
        method: 'POST',
        body,
        signal,
      }),
    staleTime: 0,
    gcTime: 0,
  })
}

export function apiKeysQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'api-keys'] as const,
    queryFn: ({ signal }) =>
      api<ApiKeysPayload>('/api/panel/api-keys', { signal }),
  })
}

export function keyStatsQueryOptions(id: string) {
  return queryOptions({
    queryKey: ['panel', 'api-keys', id, 'stats'] as const,
    queryFn: ({ signal }) =>
      api<KeyStatsPayload>(
        `/api/panel/api-keys/${encodeURIComponent(id)}/stats`,
        { signal }
      ),
  })
}

const GROUPS_URL =
  '/api/panel/models?purpose=image_only&permission_tier=platform&group_id=1&pool_binding_mode=all_resources&pool_ids='

export function keyGroupsQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'key-groups'] as const,
    queryFn: async ({ signal }) => {
      const { groups } = await api<{
        groups?: { id: number; name: string; rate_multiplier: number }[]
      }>(GROUPS_URL, { signal })
      if (!Array.isArray(groups)) throw new Error('当前网关未提供计费分组')
      return groups
    },
    retry: false,
    meta: { silent: true },
  })
}
