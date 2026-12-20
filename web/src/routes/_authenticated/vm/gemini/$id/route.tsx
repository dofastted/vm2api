import { createFileRoute, redirect } from '@tanstack/react-router'
import { meQueryOptions } from '@/features/auth/queries'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { GeminiDetailPage } from '@/features/vm/gemini-detail-page'

export const Route = createFileRoute('/_authenticated/vm/gemini/$id')({
  validateSearch: (
    search: Record<string, unknown>
  ): { action?: 'proxy' | 'test' | 'reauth' } => {
    const { action } = search
    return action === 'proxy' || action === 'test' || action === 'reauth'
      ? { action }
      : {}
  },
  beforeLoad: ({ context: { queryClient } }) => {
    // 父布局只检查 vm 视图。宿主库存、凭据与环境操作另需管理员权限。
    if (queryClient.getQueryData(meQueryOptions().queryKey)?.role !== 'admin') {
      throw redirect({ to: '/vm', replace: true })
    }
  },
  loader: ({ context: { queryClient } }) => {
    void queryClient
      .ensureQueryData(proxiesQueryOptions())
      .catch(() => undefined)
    void import('@/features/import/gemini-operations')
      .then(({ geminiInventoryOptions }) =>
        queryClient.ensureQueryData(geminiInventoryOptions())
      )
      .catch(() => undefined)
  },
  component: GeminiDetailPage,
})
