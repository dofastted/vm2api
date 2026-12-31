import { keepPreviousData, queryOptions } from '@tanstack/react-query'
import { api } from '@/lib/api'

export function personaPreviewVarsQueryOptions(
  timezone: string,
  model = 'claude-sonnet-5-5'
) {
  const normalizedModel = model.trim() || 'claude-sonnet-5-5'
  return queryOptions({
    queryKey: [
      'panel',
      'persona',
      'preview-vars',
      timezone,
      normalizedModel,
    ] as const,
    queryFn: () =>
      api<{ vars: Record<string, string> }>(
        `/api/panel/persona/preview-vars?timezone=${encodeURIComponent(timezone)}&model=${encodeURIComponent(normalizedModel)}`
      ),
    staleTime: Infinity,
    placeholderData: keepPreviousData,
  })
}
