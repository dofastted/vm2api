import { useEffect } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import {
  createFileRoute,
  redirect,
  useNavigate,
  useRouterState,
} from '@tanstack/react-router'
import { useAuthStore } from '@/stores/auth-store'
import { ApiError } from '@/lib/api'
import { hasSession } from '@/lib/session'
import { Skeleton } from '@/components/ui/skeleton'
import { AuthenticatedLayout } from '@/components/layout/authenticated-layout'
import {
  CardGridSkeleton,
  PageHeaderSkeleton,
  SectionSkeleton,
} from '@/components/page-skeletons'
import { AuthenticatedError } from '@/features/auth/authenticated-route-shell'
import { meQueryOptions } from '@/features/auth/queries'
import { guardPanelRoute } from '@/features/auth/route-guard'
import { FleetActions } from '@/features/fleet/fleet-actions'

export const Route = createFileRoute('/_authenticated')({
  beforeLoad: async ({ context, location, preload }) => {
    if (!hasSession()) {
      // Bare console entry is the public welcome; deep links go to the sign-in page.
      if (location.pathname === '/') throw redirect({ to: '/welcome' })
      throw redirect({ to: '/login', search: { redirect: location.href } })
    }
    await guardPanelRoute({
      queryClient: context.queryClient,
      location,
      preload,
    })
  },
  pendingMs: 150,
  pendingMinMs: 200,
  pendingComponent: () => (
    <div
      data-shell='authenticated-pending-shell'
      className='flex min-h-dvh w-full bg-background'
    >
      <aside
        aria-hidden='true'
        className='hidden w-64 shrink-0 flex-col gap-3 border-r bg-sidebar p-4 md:flex'
      >
        <Skeleton className='h-8 w-36' />
        <div className='mt-2 space-y-2'>
          {Array.from({ length: 8 }).map((_, i) => (
            <Skeleton key={i} className='h-8 w-full' />
          ))}
        </div>
      </aside>
      <div className='flex min-w-0 flex-1 flex-col'>
        <header
          aria-hidden='true'
          className='flex h-14 items-center justify-between border-b px-4'
        >
          <Skeleton className='h-6 w-32' />
          <div className='flex items-center gap-2'>
            <Skeleton className='h-8 w-24' />
            <Skeleton className='size-8 rounded-full' />
          </div>
        </header>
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
      </div>
    </div>
  ),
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
      queryClient.removeQueries({ queryKey: meQueryOptions().queryKey })
      navigate({ to: '/login' })
    }
  }, [meQuery.error, signOut, queryClient, navigate])
  if (meQuery.error instanceof ApiError && meQuery.error.status === 401) {
    return null
  }
  return (
    <AuthenticatedLayout
      headerActions={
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
  )
}
