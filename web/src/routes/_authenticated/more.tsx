import { lazy, Suspense } from 'react'
import { createFileRoute, Navigate } from '@tanstack/react-router'
import { useIsMobile } from '@/hooks/use-mobile'

const MorePage = lazy(() =>
  import('@/features/mobile/more-page').then((m) => ({ default: m.MorePage }))
)

/** 全部页面的清单只有手机版；电脑上有侧栏，回默认首页。 */
function MoreRoute() {
  if (!useIsMobile()) return <Navigate to='/' replace />
  return (
    <Suspense fallback={null}>
      <MorePage />
    </Suspense>
  )
}

export const Route = createFileRoute('/_authenticated/more')({
  component: MoreRoute,
})
