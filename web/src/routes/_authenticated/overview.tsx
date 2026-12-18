import { createFileRoute } from '@tanstack/react-router'
import { canOpenPath } from '@/config/nav'
import { ApiError } from '@/lib/api'
import { handleServerError } from '@/lib/handle-server-error'
import { hasSession } from '@/lib/session'
import { meQueryOptions } from '@/features/auth/queries'
import { OverviewPage } from '@/features/overview'
import { dashboardQueryOptions } from '@/features/overview/queries'

// 与全局 staleTime 对齐：悬停预取刚失败后紧接着点击共享同一轮失败结果，
// 避免重复发请求与二次弹错；超过冷却窗口或手动 invalidate 后可自动恢复。
const ERROR_COOLDOWN_MS = 30_000

export const Route = createFileRoute('/_authenticated/overview')({
  loader: ({ context, preload }) => {
    if (!hasSession()) return
    const qc = context.queryClient
    const prefetch = (views?: readonly string[] | null) => {
      if (!canOpenPath(views, '/overview')) return
      const options = dashboardQueryOptions()
      const query = qc.getQueryCache().find({ queryKey: options.queryKey })
      const state = query?.state
      const meta = query?.options.meta as { silent?: boolean } | undefined
      if (
        state?.status === 'error' &&
        state.data === undefined &&
        Date.now() - state.errorUpdatedAt < ERROR_COOLDOWN_MS
      ) {
        if (
          !preload &&
          meta?.silent &&
          !(state.error instanceof ApiError && state.error.status === 401)
        ) {
          meta.silent = false
          handleServerError(state.error)
        }
        return
      }
      if (!preload && state?.fetchStatus === 'fetching' && meta?.silent) {
        meta.silent = false
      }
      void qc
        .ensureQueryData(
          preload ? { ...options, meta: { silent: true } } : options
        )
        .catch(() => undefined)
    }
    const cachedMe = qc.getQueryData(meQueryOptions().queryKey)
    if (cachedMe) return prefetch(cachedMe.views)
    // `_authenticated` 的 `beforeLoad` 已走 `guardPanelRoute`；仅兜底直接调用 loader 的场景。
    return qc
      .ensureQueryData(meQueryOptions())
      .then((me) => prefetch(me.views))
      .catch(() => undefined)
  },
  component: OverviewPage,
})
