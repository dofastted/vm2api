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
  /** 手机版的顶栏，传了就换掉电脑版那一条。 */
  header?: ReactNode
  /** 手机版的底部导航。 */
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
              // Set content container, so we can use container queries
              '@container/content min-w-0 pt-safe',

              // If layout is fixed, set the height
              // to 100dvh to match mobile dynamic viewport height
              'has-data-[layout=fixed]:h-dvh',

              // If layout is fixed and sidebar is inset on md+,
              // subtract the inset outer margins (md:m-2) to prevent overflow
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
