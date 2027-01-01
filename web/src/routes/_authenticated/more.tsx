import { createFileRoute, Navigate } from '@tanstack/react-router'
import { useIsMobile } from '@/hooks/use-mobile'
import { MorePage } from '@/features/mobile/more-page'

function MoreRoute() {
  if (!useIsMobile()) return <Navigate to='/' replace />
  return <MorePage />
}

export const Route = createFileRoute('/_authenticated/more')({
  component: MoreRoute,
})
