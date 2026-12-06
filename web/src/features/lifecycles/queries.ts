import { keepPreviousData, queryOptions } from '@tanstack/react-query'
import {
  fetchCredentialLifecycleEvents,
  fetchCredentialLifecycles,
  type CredentialLifecycleEventsQueryParams,
  type CredentialLifecyclesQueryParams,
} from '@/lib/api'

export function credentialLifecyclesQueryOptions(
  params: CredentialLifecyclesQueryParams
) {
  return queryOptions({
    queryKey: ['panel', 'credential-lifecycles', 'list', params] as const,
    queryFn: ({ signal }) => fetchCredentialLifecycles(params, signal),
    placeholderData: keepPreviousData,
    staleTime: 15_000,
  })
}

export function credentialLifecycleEventsQueryOptions(
  params: CredentialLifecycleEventsQueryParams,
  enabled = true
) {
  return queryOptions({
    queryKey: ['panel', 'credential-lifecycles', 'events', params] as const,
    queryFn: ({ signal }) => fetchCredentialLifecycleEvents(params, signal),
    placeholderData: keepPreviousData,
    enabled,
    staleTime: 15_000,
  })
}
