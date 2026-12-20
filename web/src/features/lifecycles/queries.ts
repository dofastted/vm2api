import { keepPreviousData, queryOptions } from '@tanstack/react-query'
import {
  fetchCredentialLifecycleEvents,
  fetchCredentialLifecycles,
  type CredentialLifecycleEventsQueryParams,
  type CredentialLifecyclesQueryParams,
} from '@/lib/api'

// An admin may revoke a slot in another session. Revalidate visible tenant
// data on focus and while open, and discard it when the view goes away.
export function lifecycleRefreshOptions(tenant: boolean) {
  return tenant
    ? {
        staleTime: 0,
        gcTime: 0,
        refetchOnWindowFocus: true,
        refetchInterval: 30_000,
      }
    : { placeholderData: keepPreviousData, staleTime: 15_000 }
}

export function credentialLifecyclesQueryOptions(
  params: CredentialLifecyclesQueryParams
) {
  return queryOptions({
    queryKey: ['panel', 'credential-lifecycles', 'list', params] as const,
    queryFn: ({ signal }) => fetchCredentialLifecycles(params, signal),
  })
}

export function credentialLifecycleEventsQueryOptions(
  params: CredentialLifecycleEventsQueryParams,
  enabled = true
) {
  return queryOptions({
    queryKey: ['panel', 'credential-lifecycles', 'events', params] as const,
    queryFn: ({ signal }) => fetchCredentialLifecycleEvents(params, signal),
    enabled,
  })
}
