import type { QueryClient } from '@tanstack/react-query'
import { createRootRouteWithContext, Outlet } from '@tanstack/react-router'
import { Toaster } from '@/components/ui/sonner'
import { BackToMobile } from '@/components/back-to-mobile'
import { NavigationProgress } from '@/components/navigation-progress'
import { GeneralError } from '@/features/errors/general-error'
import { NotFoundError } from '@/features/errors/not-found-error'

export const Route = createRootRouteWithContext<{
  queryClient: QueryClient
}>()({
  component: RootComponent,
  notFoundComponent: NotFoundError,
  errorComponent: GeneralError,
})

function RootComponent() {
  return (
    <>
      <NavigationProgress />
      <Outlet />
      <BackToMobile />
      <Toaster
        duration={4000}
        offset={{ bottom: 'calc(24px + var(--mobile-nav-h))' }}
        mobileOffset={{ bottom: 'calc(16px + var(--mobile-nav-h))' }}
      />
    </>
  )
}
