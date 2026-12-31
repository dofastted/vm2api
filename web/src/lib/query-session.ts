import type { QueryClient } from '@tanstack/react-query'

export async function resetPanelQuerySession(
  queryClient: QueryClient
): Promise<void> {
  const cancelling = queryClient.cancelQueries()
  queryClient.clear()
  await cancelling
}
