import { createFileRoute } from '@tanstack/react-router'
import { SettingsPage } from '@/features/settings'
import { routingQueryOptions } from '@/features/settings/queries'

export const Route = createFileRoute('/_authenticated/settings/$tab')({
  loader: ({ context }) => {
    // Non-blocking ensureQueryData: preloads routing on hover without blocking non-routing tabs or bypassing QueryGate error UI.
    void context.queryClient
      .ensureQueryData(routingQueryOptions())
      .catch(() => {})
  },
  component: SettingsPage,
})
