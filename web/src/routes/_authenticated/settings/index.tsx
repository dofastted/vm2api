import { createFileRoute, redirect } from '@tanstack/react-router'
import { DEFAULT_SETTINGS_TAB } from '@/features/settings/navigation'

export const Route = createFileRoute('/_authenticated/settings/')({
  beforeLoad: () => {
    throw redirect({
      to: '/settings/$tab',
      params: { tab: DEFAULT_SETTINGS_TAB },
    })
  },
})
