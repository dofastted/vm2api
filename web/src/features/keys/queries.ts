import { queryOptions } from '@tanstack/react-query'
import type {
  ApiKeysPayload,
  KeyScope,
  KeyScopePreview,
  KeyStatsPayload,
} from '@/types/panel-keys'
import { api } from '@/lib/api'

/** 这组选择保存后能用什么。只读；带 keyId 时还会返回相对现状的增减。 */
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
    // 分组池成员随时会变，每次打开都重新算，不留旧结果。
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

/** 可选的计费分组。后端只在生图候选接口里返回这份列表。 */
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
    // 字段旁边已写明原因，不再弹全局提示。
    meta: { silent: true },
  })
}
