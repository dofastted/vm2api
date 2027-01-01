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
  header?: ReactNode
  bottomNav?: ReactNode
}

export function AuthenticatedLayout({
  children,
  headerActions,
  header,
  bottomNav,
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
              '@container/content min-w-0 pt-safe',

              'has-data-[layout=fixed]:h-dvh',

              'md:peer-data-[variant=inset]:has-data-[layout=fixed]:h-[calc(100dvh-(var(--spacing)*4))]'
            )}
          >
            {header ?? <AppHeader actions={headerActions} />}
            <BackendModeBanner />
            {children ?? <Outlet />}
          </SidebarInset>
          {bottomNav}
          <StarHint />
        </SidebarProvider>
      </LayoutProvider>
    </SearchProvider>
  )
}
