import { lazy, Suspense, useEffect, type ReactNode } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import {
  createFileRoute,
  redirect,
  useNavigate,
  useRouterState,
} from '@tanstack/react-router'
import { useAuthStore } from '@/stores/auth-store'
import { ApiError } from '@/lib/api'
import { resetPanelQuerySession } from '@/lib/query-session'
import { hasSession } from '@/lib/session'
import { useIsMobile } from '@/hooks/use-mobile'
import { AuthenticatedLayout } from '@/components/layout/authenticated-layout'
import {
  CardGridSkeleton,
  PageHeaderSkeleton,
  SectionSkeleton,
} from '@/components/page-skeletons'
import { AuthenticatedError } from '@/features/auth/authenticated-route-shell'
import { PanelCapabilitiesProvider } from '@/features/auth/capabilities'
import { meQueryOptions } from '@/features/auth/queries'
import { guardPanelRoute } from '@/features/auth/route-guard'
import { FleetActions } from '@/features/fleet/fleet-actions'

const MobileHeader = lazy(() =>
  import('@/features/mobile/mobile-shell').then((m) => ({
    default: m.MobileHeader,
  }))
)
const MobileNav = lazy(() =>
  import('@/features/mobile/mobile-shell').then((m) => ({
    default: m.MobileNav,
  }))
)

/** 手机上换成精简顶栏和底部导航；电脑上不下载这部分代码。 */
function PanelLayout({
  actions,
  children,
}: {
  actions?: ReactNode
  children?: ReactNode
}) {
  const isMobile = useIsMobile()
  return (
    <AuthenticatedLayout
      headerActions={actions}
      header={
        isMobile ? (
          <Suspense
            fallback={<div className='h-(--app-header-height) shrink-0' />}
          >
            <MobileHeader actions={actions} />
          </Suspense>
        ) : undefined
      }
      bottomNav={
        isMobile ? (
          <Suspense fallback={null}>
            <MobileNav />
          </Suspense>
        ) : undefined
      }
    >
      {children}
    </AuthenticatedLayout>
  )
}

function AuthenticatedPending() {
  return (
    <PanelLayout>
      <main
        id='main-content'
        tabIndex={-1}
        aria-busy='true'
        className='mx-auto w-full max-w-7xl space-y-4 p-4'
      >
        <PageHeaderSkeleton />
        <CardGridSkeleton cards={4} />
        <SectionSkeleton rows={4} />
      </main>
    </PanelLayout>
  )
}

export const Route = createFileRoute('/_authenticated')({
  beforeLoad: async ({ context, location, preload }) => {
    if (!hasSession()) {
      // Bare console entry is the public welcome; deep links go to the sign-in page.
      if (location.pathname === '/') throw redirect({ to: '/welcome' })
      throw redirect({ to: '/login', search: { redirect: location.href } })
    }
    // 静态图表分包不含敏感数据，可在 ACL 校验（me）期间并行预热，不绕过任何接口权限检查。
    if (location.pathname === '/statistics') {
      void import('@/features/statistics/statistics-area-chart-loader')
        .then((m) => m.warmStatisticsAreaChart())
        .catch(() => undefined)
    }
    await guardPanelRoute({
      queryClient: context.queryClient,
      location,
      preload,
    })
  },
  pendingMs: 150,
  pendingMinMs: 0,
  pendingComponent: AuthenticatedPending,
  errorComponent: AuthenticatedError,
  component: Authenticated,
})

function Authenticated() {
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const onKernelPage = useRouterState({
    select: (state) => state.location.pathname === '/wrap',
  })
  const onOverviewPage = useRouterState({
    select: (state) =>
      state.matches.some(
        (match) => match.routeId === '/_authenticated/overview'
      ),
  })
  const meQuery = useQuery(meQueryOptions())
  const isAdmin = meQuery.data?.role === 'admin'
  const setMe = useAuthStore((s) => s.setMe)
  const signOut = useAuthStore((s) => s.signOut)
  useEffect(() => {
    if (meQuery.data) setMe(meQuery.data)
  }, [meQuery.data, setMe])
  useEffect(() => {
    if (meQuery.error instanceof ApiError && meQuery.error.status === 401) {
      signOut()
      void resetPanelQuerySession(queryClient)
      navigate({ to: '/login' })
    }
  }, [meQuery.error, signOut, queryClient, navigate])
  if (meQuery.error instanceof ApiError && meQuery.error.status === 401) {
    return null
  }
  return (
    <PanelCapabilitiesProvider>
      <PanelLayout
        actions={
          onKernelPage ? null : (
            <FleetActions
              onRefresh={
                onOverviewPage && isAdmin
                  ? async (qc) => {
                      const { refreshOverviewGemini } =
                        await import('@/features/overview/refresh')
                      await refreshOverviewGemini(qc, true)
                    }
                  : undefined
              }
            />
          )
        }
      />
    </PanelCapabilitiesProvider>
  )
}
