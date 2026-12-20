import type { QueryClient } from '@tanstack/react-query'

/**
 * Cancel all in-flight queries and clear the entire TanStack Query cache on
 * login, logout, 401 expiry, or account switch so data prefetched or loaded
 * under one account can never leak into another account's view.
 */
export async function resetPanelQuerySession(
  queryClient: QueryClient
): Promise<void> {
  const cancelling = queryClient.cancelQueries()
  queryClient.clear()
  await cancelling
}
