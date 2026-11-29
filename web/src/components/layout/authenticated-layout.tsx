import type { ReactNode } from 'react'
import { Outlet } from '@tanstack/react-router'
import { getCookie } from '@/lib/cookies'
import { cn } from '@/lib/utils'
import { LayoutProvider } from '@/context/layout-provider'
import { SearchProvider } from '@/context/search-provider'
import { SidebarInset, SidebarProvider } from '@/components/ui/sidebar'
import { AppHeader } from '@/components/layout/app-header'
import { AppSidebar } from '@/components/layout/app-sidebar'
import { StarHint } from '@/components/layout/star-hint'
import { SkipToMain } from '@/components/skip-to-main'
import { BackendModeBanner } from '@/features/afo/backend-mode-banner'

type AuthenticatedLayoutProps = {
  children?: ReactNode
  headerActions?: ReactNode
}

export function AuthenticatedLayout({
  children,
  headerActions,
}: AuthenticatedLayoutProps) {
  const defaultOpen = getCookie('sidebar_state') !== 'false'
  return (
    <SearchProvider>
      <LayoutProvider>
        <SidebarProvider defaultOpen={defaultOpen}>
          <SkipToMain />
          <AppSidebar />
          <SidebarInset
            className={cn(
              // Set content container, so we can use container queries
              '@container/content',

              // If layout is fixed, set the height
              // to 100svh to prevent overflow
              'has-data-[layout=fixed]:h-svh',

              // If layout is fixed and sidebar is inset,
              // set the height to 100svh - spacing (total margins) to prevent overflow
              'peer-data-[variant=inset]:has-data-[layout=fixed]:h-[calc(100svh-(var(--spacing)*4))]'
            )}
          >
            <AppHeader actions={headerActions} />
            <BackendModeBanner />
            {children ?? <Outlet />}
          </SidebarInset>
          <StarHint />
        </SidebarProvider>
      </LayoutProvider>
    </SearchProvider>
  )
}
