import { createFileRoute, redirect } from '@tanstack/react-router'
import { consoleEntry } from '@/config/nav'
import { hasSession } from '@/lib/session'
import { onboardingQueryOptions } from '@/features/welcome/queries'

export const Route = createFileRoute('/_authenticated/')({
  beforeLoad: async ({ context }) => {
    // Guard: router can still run this hook after layout redirect; sessionless fetch would 401.
    if (!hasSession()) throw redirect({ to: '/welcome' })
    let needsWelcome = false
    try {
      const data = await context.queryClient.ensureQueryData(
        onboardingQueryOptions()
      )
      needsWelcome = Boolean(data.needs_welcome)
    } catch {
      throw redirect({ to: consoleEntry() })
    }
    throw redirect({ to: needsWelcome ? '/welcome' : consoleEntry() })
  },
})
