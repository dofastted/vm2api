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
import { AuthenticatedLayout } from '@/components/layout/authenticated-layout'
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
              onOverviewPage
                ? async (qc) => {
                    const { refreshOverviewGemini } =
                      await import('@/features/overview/refresh')
                    await refreshOverviewGemini(
                      qc,
                      meQuery.data?.role === 'admin'
                    )
                  }
                : undefined
            }
          />
        )
      }
    />
  )
}
