import { createFileRoute, redirect } from '@tanstack/react-router'
import { SettingsPage } from '@/features/settings'
import { movedSettingsTab } from '@/features/settings/navigation'
import { routingQueryOptions } from '@/features/settings/queries'

export const Route = createFileRoute('/_authenticated/settings/$tab')({
  beforeLoad: ({ params, location }) => {
    const tab = movedSettingsTab(params.tab)
    if (tab) {
      throw redirect({
        to: '/settings/$tab',
        params: { tab },
        hash: location.hash,
        replace: true,
      })
    }
  },
  loader: ({ context }) => {
    // Non-blocking ensureQueryData: preloads routing on hover without blocking non-routing tabs or bypassing QueryGate error UI.
    void context.queryClient
      .ensureQueryData(routingQueryOptions())
      .catch(() => {})
  },
  component: SettingsPage,
})
