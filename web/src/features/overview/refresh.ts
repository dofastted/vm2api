import type { QueryClient } from '@tanstack/react-query'
import { GEMINI_INVENTORY_KEY } from '@/features/import/gemini-operations'

export async function refreshOverviewGemini(qc: QueryClient, isAdmin: boolean) {
  if (!isAdmin) return
  await qc.refetchQueries(
    {
      queryKey: GEMINI_INVENTORY_KEY,
      type: 'active',
    },
    { throwOnError: true }
  )
}
